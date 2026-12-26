//! 宿主客户端生命周期：首次启动失败、就绪事件、退避重拉、不可用期间请求、勾选态重放与并发、
//! 请求退出、写入失败/取消后的连接收回与重连。

mod common;

use std::io;
use std::time::{Duration, Instant};

use ble_notification_sync_web::tray_host::{
    TrayHost, TrayHostError, TrayHostEvent, TrayHostLaunch, TrayHostTiming, TrayNotification,
};
use ble_notification_sync_web::tray_menu::TrayMenuId;
use serde_json::Value;
use tokio::sync::broadcast::error::TryRecvError;

use common::{
    fast_timing, process_alive, recv_event, start_fake, wait_for_received, wait_for_started,
    wait_for_stopped, wait_until, TestDir, EVENT_TIMEOUT,
};

fn notification(title: &str, body: &str) -> TrayNotification {
    TrayNotification {
        title: title.to_string(),
        body: body.to_string(),
        icon: None,
        expire_after: None,
    }
}

fn large_notification(body_len: usize, tag: &str) -> TrayNotification {
    TrayNotification {
        title: format!("大消息-{}", tag),
        body: "a".repeat(body_len),
        icon: None,
        expire_after: None,
    }
}

/// 构造 JSON 行内容恰好 65536 字节（不含换行）的通知：加上换行后 65537 字节，
/// 超过 Linux/Windows 默认管道缓冲（64 KiB），写入方会真正阻塞在管道上。
fn notification_at_line_limit(id: &str) -> TrayNotification {
    let base = serde_json::to_string(&serde_json::json!({
        "type": "notify",
        "id": id,
        "title": "a",
        "body": "a",
    }))
    .unwrap()
    .len();
    let mut body = String::with_capacity(65536 - base + 1);
    body.push('a');
    for _ in 0..65536 - base {
        body.push('a');
    }
    TrayNotification {
        title: "a".to_string(),
        body,
        icon: None,
        expire_after: None,
    }
}

async fn expect_unavailable_event(
    rx: &mut tokio::sync::broadcast::Receiver<TrayHostEvent>,
) -> String {
    match recv_event(rx, EVENT_TIMEOUT).await {
        TrayHostEvent::Unavailable { reason } => reason,
        other => panic!("期望 Unavailable 事件，实际 {:?}", other),
    }
}

async fn expect_ready_event(
    rx: &mut tokio::sync::broadcast::Receiver<TrayHostEvent>,
) -> (u32, u32) {
    match recv_event(rx, EVENT_TIMEOUT).await {
        TrayHostEvent::Ready { pid, protocol } => (pid, protocol),
        other => panic!("期望 Ready 事件，实际 {:?}", other),
    }
}

async fn start_error(launch: TrayHostLaunch, timing: TrayHostTiming) -> TrayHostError {
    match TrayHost::start_with_timing(launch, timing).await {
        Ok(_) => panic!("首次启动应失败，但返回了 Ok"),
        Err(error) => error,
    }
}

#[test]
fn default_timing_matches_documented_contract() {
    let timing = TrayHostTiming::default();
    assert_eq!(timing.ready_timeout, Duration::from_secs(15));
    assert_eq!(timing.request_timeout, Duration::from_secs(5));
    assert_eq!(
        timing.reconnect_backoff,
        vec![
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(8),
            Duration::from_secs(16),
            Duration::from_secs(30),
        ]
    );
    assert_eq!(timing.backoff_reset_after, Duration::from_secs(30));
    assert_eq!(timing.shutdown_grace, Duration::from_secs(2));
}

#[tokio::test]
async fn start_rejects_empty_reconnect_backoff() {
    let dir = TestDir::new("host-invalid-timing");
    let mut timing = fast_timing();
    timing.reconnect_backoff = Vec::new();

    let error = start_error(dir.fake_launch(), timing).await;
    match &error {
        TrayHostError::InvalidTiming(reason) => assert_eq!(*reason, "重拉间隔序列不能为空"),
        other => panic!("期望 InvalidTiming，实际 {:?}", other),
    }
    assert!(error.to_string().contains("时序"), "{}", error);
    assert!(dir.starts().is_empty(), "时序无效时不应拉起宿主");
}

#[tokio::test]
async fn start_fails_with_spawn_error_when_host_executable_missing() {
    let dir = TestDir::new("host-missing");
    let missing = dir.path().join("no-such-host");
    let launch = TrayHostLaunch {
        host_path: missing.clone(),
        config_path: dir.config_path(),
        aumid: None,
    };
    let started = Instant::now();
    let error = start_error(launch, fast_timing()).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "可执行文件不存在应立即失败，不应重试"
    );
    match &error {
        TrayHostError::Spawn { host_path, source } => {
            assert_eq!(host_path, &missing);
            assert_eq!(source.kind(), io::ErrorKind::NotFound);
        }
        other => panic!("期望 Spawn 错误，实际 {:?}", other),
    }
    let text = error.to_string();
    assert!(text.contains("无法启动托盘宿主"), "{}", text);
    assert!(text.contains("no-such-host"), "{}", text);
    assert!(dir.starts().is_empty());
}

#[tokio::test]
async fn start_fails_when_host_exits_before_ready_and_carries_fatal_error() {
    let dir = TestDir::new("host-exit-before-ready");
    dir.control("error CONFIG_ERROR true 配置已损坏");
    dir.control("exit 3");

    let error = start_error(dir.fake_launch(), fast_timing()).await;
    let reason = match &error {
        TrayHostError::ExitedBeforeReady { reason } => reason.clone(),
        other => panic!("期望 ExitedBeforeReady，实际 {:?}", other),
    };
    assert!(reason.contains("CONFIG_ERROR"), "{}", reason);
    assert!(reason.contains("配置已损坏"), "{}", reason);
    assert!(reason.contains('3'), "退出原因应包含退出码: {}", reason);
    assert_eq!(dir.starts().len(), 1);

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(dir.starts().len(), 1, "首次就绪前退出不应重试");
}

#[tokio::test]
async fn start_fails_with_ready_timeout_and_kills_host_without_retry() {
    let dir = TestDir::new("host-ready-timeout");
    dir.control("no_ready");
    let mut timing = fast_timing();
    timing.ready_timeout = Duration::from_millis(150);

    let started = Instant::now();
    let error = start_error(dir.fake_launch(), timing).await;
    let elapsed = started.elapsed();
    match &error {
        TrayHostError::ReadyTimeout { timeout } => {
            assert_eq!(*timeout, Duration::from_millis(150))
        }
        other => panic!("期望 ReadyTimeout，实际 {:?}", other),
    }
    assert!(
        elapsed >= Duration::from_millis(120),
        "应等待到超时: {:?}",
        elapsed
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "超时后应尽快失败: {:?}",
        elapsed
    );

    let starts = dir.starts();
    assert_eq!(starts.len(), 1);
    let pid = starts[0].pid;
    wait_until(
        Duration::from_secs(2),
        "超时后宿主进程应被结束",
        || !process_alive(pid),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(dir.starts().len(), 1, "就绪超时不应自动重试");
}

#[tokio::test]
async fn first_ready_emits_no_event_and_reconnect_emits_ready_with_new_pid() {
    let dir = TestDir::new("host-ready-event");
    let host = start_fake(&dir, fast_timing()).await;
    let mut rx = host.subscribe();
    assert!(host.is_ready());

    // 首个连接的就绪由 start 返回成功表达，不产生 Ready 事件
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

    let first_starts = dir.starts();
    assert_eq!(first_starts.len(), 1);
    let first_pid = first_starts[0].pid;

    dir.control("@1 exit 7");
    let reason = expect_unavailable_event(&mut rx).await;
    assert!(!host.is_ready());
    assert!(reason.contains('7'), "退出原因应含退出码: {}", reason);

    let (pid, protocol) = expect_ready_event(&mut rx).await;
    assert_eq!(protocol, 2);
    let starts = dir.starts();
    assert_eq!(starts.len(), 2);
    assert_eq!(pid, starts[1].pid, "Ready 事件的 pid 应来自新宿主");
    assert_ne!(pid, first_pid);
    assert!(host.is_ready());
    host.shutdown().await;
}

#[tokio::test]
async fn runtime_fatal_error_precedes_unavailable_with_error_detail() {
    let dir = TestDir::new("host-runtime-fatal");
    let mut timing = fast_timing();
    timing.reconnect_backoff = vec![Duration::from_secs(5)];
    let host = start_fake(&dir, timing).await;
    let mut rx = host.subscribe();

    dir.control("@1 error TRAY_INIT_FAILED true 无法创建系统托盘");
    dir.control("@1 exit 1");

    match recv_event(&mut rx, EVENT_TIMEOUT).await {
        TrayHostEvent::HostError {
            code,
            message,
            fatal,
        } => {
            assert_eq!(code, "TRAY_INIT_FAILED");
            assert_eq!(message, "无法创建系统托盘");
            assert!(fatal);
        }
        other => panic!("期望致命 HostError，实际 {:?}", other),
    }
    let reason = expect_unavailable_event(&mut rx).await;
    assert!(
        reason.contains("TRAY_INIT_FAILED: 无法创建系统托盘"),
        "{}",
        reason
    );
    assert!(reason.contains('1'), "退出原因应包含退出码: {}", reason);
    assert!(!host.is_ready());
    assert_eq!(dir.starts().len(), 1);
    host.shutdown().await;
}

#[tokio::test]
async fn backoff_grows_and_caps_at_last_interval() {
    let dir = TestDir::new("host-backoff");
    let mut timing = fast_timing();
    // 间隔拉开一些，抵消各平台创建子进程的固定开销后仍能分辨递增与封顶
    timing.reconnect_backoff = vec![Duration::from_millis(150), Duration::from_millis(400)];
    let host = start_fake(&dir, timing).await;
    let mut rx = host.subscribe();

    let mut intervals = Vec::new();
    for generation in 1..=4 {
        assert_eq!(dir.starts().len(), generation);
        dir.control(&format!("@{} exit 1", generation));
        let _ = expect_unavailable_event(&mut rx).await;
        let started = Instant::now();
        let _ = expect_ready_event(&mut rx).await;
        intervals.push(started.elapsed());
        assert_eq!(dir.starts().len(), generation + 1);
    }

    let first = intervals[0];
    let second = intervals[1];
    let third = intervals[2];
    assert!(
        first >= Duration::from_millis(120),
        "第一次退避应等待首项间隔 150ms: {:?}",
        first
    );
    assert!(
        second >= first + Duration::from_millis(120),
        "第二次退避应增长到第二项 400ms: first={:?}, second={:?}",
        first,
        second
    );
    assert!(
        third >= Duration::from_millis(350),
        "第三次退避应封顶在末项约 400ms: {:?}",
        third
    );
    assert!(
        third <= second + Duration::from_millis(250),
        "第三次退避应保持封顶而不是继续增长: second={:?}, third={:?}",
        second,
        third
    );
    host.shutdown().await;
}

#[tokio::test]
async fn backoff_resets_after_stable_run_and_continues_after_short_run() {
    let dir = TestDir::new("host-backoff-reset");
    let mut timing = fast_timing();
    timing.reconnect_backoff = vec![Duration::from_millis(200), Duration::from_millis(500)];
    timing.backoff_reset_after = Duration::from_millis(300);
    let host = start_fake(&dir, timing).await;
    let mut rx = host.subscribe();

    // 第 1 代稳定运行超过 backoff_reset_after 后退出：属于新故障周期，间隔回到首项 200ms
    tokio::time::sleep(Duration::from_millis(380)).await;
    dir.control("@1 exit 1");
    let _ = expect_unavailable_event(&mut rx).await;
    let started = Instant::now();
    let _ = expect_ready_event(&mut rx).await;
    let after_stable = started.elapsed();
    assert!(
        after_stable >= Duration::from_millis(160),
        "稳定运行后退出应按首项间隔约 200ms 重拉: {:?}",
        after_stable
    );

    // 第 2 代就绪后很快退出：不足 backoff_reset_after，应继续沿序列递增到 500ms
    tokio::time::sleep(Duration::from_millis(20)).await;
    dir.control("@2 exit 1");
    let _ = expect_unavailable_event(&mut rx).await;
    let started = Instant::now();
    let _ = expect_ready_event(&mut rx).await;
    let after_short = started.elapsed();
    assert!(
        after_short >= after_stable + Duration::from_millis(150),
        "短时运行后退出应在上一间隔基础上继续递增: reset={:?}, continued={:?}",
        after_stable,
        after_short
    );

    // 第 3 代稳定运行后退出：再次重置到首项 200ms
    tokio::time::sleep(Duration::from_millis(380)).await;
    dir.control("@3 exit 1");
    let _ = expect_unavailable_event(&mut rx).await;
    let started = Instant::now();
    let _ = expect_ready_event(&mut rx).await;
    let reset_again = started.elapsed();
    assert!(
        reset_again + Duration::from_millis(150) <= after_short,
        "再次稳定运行后退出应重置回首项间隔: continued={:?}, reset_again={:?}",
        after_short,
        reset_again
    );
    assert_eq!(dir.starts().len(), 4);
    host.shutdown().await;
}

#[tokio::test]
async fn unavailable_host_fails_notifications_immediately_and_never_replays_them() {
    let dir = TestDir::new("host-unavailable-notify");
    dir.control("@1 no_ack");
    let mut timing = fast_timing();
    timing.request_timeout = Duration::from_secs(3);
    timing.reconnect_backoff = vec![Duration::from_millis(300)];
    let host = start_fake(&dir, timing).await;
    let mut rx = host.subscribe();

    // 在途请求：宿主已收到但不会回执，随后退出
    let request_host = host.clone();
    let in_flight = tokio::spawn(async move {
        request_host
            .notify(TrayNotification {
                title: "在途".to_string(),
                body: "不应积压".to_string(),
                icon: None,
                expire_after: None,
            })
            .await
    });
    let lines = wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;
    assert!(lines[0].contains("在途"));

    dir.control("@1 exit 1");
    let _ = expect_unavailable_event(&mut rx).await;
    assert!(!host.is_ready());

    // 在途请求被了结为不可用错误，而不是等到 request_timeout 或积压到重连后
    let result = tokio::time::timeout(Duration::from_millis(400), in_flight)
        .await
        .expect("在途请求应立即了结")
        .expect("在途请求任务异常");
    match result {
        Err(TrayHostError::Unavailable(reason)) => {
            assert!(reason.contains("正在等待重新拉起"), "{}", reason)
        }
        other => panic!("期望 Unavailable，实际 {:?}", other),
    }

    // 宿主不可用期间的新请求立即失败
    let started = Instant::now();
    let result = host.notify(notification("不可用期间", "不应写入")).await;
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "不可用期间请求应立即失败，实际耗时 {:?}",
        started.elapsed()
    );
    match result {
        Err(TrayHostError::Unavailable(reason)) => {
            assert!(reason.contains("正在等待重新拉起"), "{}", reason)
        }
        other => panic!("期望 Unavailable，实际 {:?}", other),
    }

    // 重连成功后不应补发此前失败或未完成的通知
    let _ = expect_ready_event(&mut rx).await;
    assert!(host.is_ready());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        dir.received_lines(2).is_empty(),
        "重连后不应补发不可用期间的通知: {:?}",
        dir.received_lines(2)
    );
    host.shutdown().await;
}

#[tokio::test]
async fn checked_states_are_replayed_in_menu_order_after_reconnect() {
    let dir = TestDir::new("host-replay-order");
    let host = start_fake(&dir, fast_timing()).await;
    let mut rx = host.subscribe();

    // 以与菜单顺序相反的顺序回写，验证重放按菜单顺序（ble_service、autostart、silent）
    host.set_checked(TrayMenuId::Silent, true).await.unwrap();
    host.set_checked(TrayMenuId::Autostart, true).await.unwrap();
    host.set_checked(TrayMenuId::BleService, false)
        .await
        .unwrap();
    wait_for_received(&dir, 1, 3, EVENT_TIMEOUT).await;

    dir.control("@1 exit 1");
    let _ = expect_unavailable_event(&mut rx).await;
    let (pid, _) = expect_ready_event(&mut rx).await;
    let starts = dir.starts();
    assert_eq!(starts.len(), 2);
    assert_eq!(pid, starts[1].pid);

    assert_eq!(
        dir.received_lines(2),
        vec![
            r#"{"type":"update","id":"ble_service","checked":false}"#,
            r#"{"type":"update","id":"autostart","checked":true}"#,
            r#"{"type":"update","id":"silent","checked":true}"#,
        ]
    );
    host.shutdown().await;
}

#[tokio::test]
async fn checked_write_concurrent_with_replay_wins_as_final_state() {
    let dir = TestDir::new("host-replay-concurrent");
    let host = start_fake(&dir, fast_timing()).await;
    let mut rx = host.subscribe();

    host.set_checked(TrayMenuId::BleService, true)
        .await
        .unwrap();
    host.set_checked(TrayMenuId::Autostart, false)
        .await
        .unwrap();

    // 第 2 代回执延迟，给重放期间发起并发回写留出时间
    dir.control("@2 ack_delay_ms 150");
    dir.control("@1 exit 1");
    let _ = expect_unavailable_event(&mut rx).await;

    let lines = wait_for_received(&dir, 2, 1, EVENT_TIMEOUT).await;
    assert_eq!(
        lines[0],
        r#"{"type":"update","id":"ble_service","checked":true}"#
    );

    // 重放仍在等待第一项回执时，调用方把 ble_service 改回 false
    let write_host = host.clone();
    let write_task =
        tokio::spawn(async move { write_host.set_checked(TrayMenuId::BleService, false).await });

    let write_result = tokio::time::timeout(Duration::from_secs(3), write_task)
        .await
        .expect("重放期间发起的回写应在限定时间内完成")
        .expect("回写任务异常");
    assert!(write_result.is_ok(), "并发回写应成功: {:?}", write_result);

    // 重放按旧值恢复两项后，调用方的回写最后落地，最终以调用方为准
    assert_eq!(
        dir.received_lines(2),
        vec![
            r#"{"type":"update","id":"ble_service","checked":true}"#,
            r#"{"type":"update","id":"autostart","checked":false}"#,
            r#"{"type":"update","id":"ble_service","checked":false}"#,
        ]
    );
    // 重放完成后才有 Ready
    let _ = expect_ready_event(&mut rx).await;
    host.shutdown().await;
}

#[tokio::test]
async fn concurrent_checked_writes_to_same_item_are_serialized() {
    let dir = TestDir::new("host-checked-serialized");
    dir.control("@1 ack_delay_ms 120");
    let host = start_fake(&dir, fast_timing()).await;

    let first_host = host.clone();
    let first =
        tokio::spawn(async move { first_host.set_checked(TrayMenuId::Autostart, true).await });
    wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;

    let second_host = host.clone();
    let second =
        tokio::spawn(async move { second_host.set_checked(TrayMenuId::Autostart, false).await });

    let first_result = tokio::time::timeout(Duration::from_secs(2), first)
        .await
        .expect("第一次回写超时")
        .expect("第一次回写任务异常");
    assert!(first_result.is_ok(), "第一次回写应成功: {:?}", first_result);
    let second_result = tokio::time::timeout(Duration::from_secs(2), second)
        .await
        .expect("第二次回写超时")
        .expect("第二次回写任务异常");
    assert!(
        second_result.is_ok(),
        "第二次回写应成功: {:?}",
        second_result
    );

    assert_eq!(
        dir.received_lines(1),
        vec![
            r#"{"type":"update","id":"autostart","checked":true}"#,
            r#"{"type":"update","id":"autostart","checked":false}"#,
        ]
    );
    host.shutdown().await;
}

#[tokio::test]
async fn shutdown_stops_host_and_rejects_requests_on_all_clones() {
    let dir = TestDir::new("host-shutdown");
    let host = start_fake(&dir, fast_timing()).await;
    let clone = host.clone();
    let mut rx = host.subscribe();
    let starts = dir.starts();
    assert_eq!(starts.len(), 1);
    let pid = starts[0].pid;

    host.shutdown().await;
    wait_for_stopped(&dir, 1, EVENT_TIMEOUT).await;
    wait_until(Duration::from_secs(2), "宿主进程应结束", || {
        !process_alive(pid)
    })
    .await;
    assert!(!host.is_ready());
    assert!(!clone.is_ready());

    let lines = dir.received_lines(1);
    assert_eq!(
        lines.last().map(String::as_str),
        Some(r#"{"type":"shutdown"}"#),
        "应收到 shutdown 请求: {:?}",
        lines
    );

    let result = clone.notify(notification("标题", "正文")).await;
    match result {
        Err(TrayHostError::Unavailable(reason)) => assert!(reason.contains("已停止"), "{}", reason),
        other => panic!("停止后的通知应立即失败，实际 {:?}", other),
    }
    let result = clone.set_checked(TrayMenuId::Silent, true).await;
    match result {
        Err(TrayHostError::Unavailable(reason)) => assert!(reason.contains("已停止"), "{}", reason),
        other => panic!("停止后的勾选回写应立即失败，实际 {:?}", other),
    }

    // 重复调用 shutdown 幂等且快速返回
    tokio::time::timeout(Duration::from_millis(300), host.shutdown())
        .await
        .expect("重复 shutdown 应立即返回");

    assert!(
        matches!(rx.try_recv(), Err(TryRecvError::Empty)),
        "正常停止不应产生 Unavailable/Ready 事件"
    );
}

#[tokio::test]
async fn dropping_last_handle_stops_host() {
    let dir = TestDir::new("host-drop");
    let host = start_fake(&dir, fast_timing()).await;
    let pid = dir.starts()[0].pid;

    drop(host);
    wait_for_stopped(&dir, 1, EVENT_TIMEOUT).await;
    wait_until(
        Duration::from_secs(2),
        "释放最后一个句柄后宿主应收尾",
        || !process_alive(pid),
    )
    .await;
    let lines = dir.received_lines(1);
    assert_eq!(
        lines.last().map(String::as_str),
        Some(r#"{"type":"shutdown"}"#)
    );
}

#[tokio::test]
async fn shutdown_kills_host_ignoring_shutdown_after_grace_period() {
    let dir = TestDir::new("host-shutdown-grace");
    dir.control("freeze_stdin");
    let mut timing = fast_timing();
    timing.shutdown_grace = Duration::from_millis(150);
    let host = start_fake(&dir, timing).await;
    let pid = dir.starts()[0].pid;

    let started = Instant::now();
    host.shutdown().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(120),
        "应等待宽限期后才强杀: {:?}",
        elapsed
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "宽限期后应尽快返回: {:?}",
        elapsed
    );
    wait_until(
        Duration::from_secs(2),
        "宿主进程应被强制结束",
        || !process_alive(pid),
    )
    .await;
    assert!(
        !dir.stopped_marker(1).exists(),
        "冻结 stdin 的宿主不会处理 shutdown，不应写出停止标记"
    );
}

#[tokio::test]
async fn local_validation_rejects_blank_text_and_non_checkable_items() {
    let dir = TestDir::new("host-validation");
    let host = start_fake(&dir, fast_timing()).await;

    for (title, body) in [("   ", "正文"), ("标题", "\t\n")] {
        let result = host
            .notify(TrayNotification {
                title: title.to_string(),
                body: body.to_string(),
                icon: None,
                expire_after: None,
            })
            .await;
        match result {
            Err(TrayHostError::BlankText) => {}
            other => panic!("空白文本应被拒绝，实际 {:?}", other),
        }
    }
    let result = host.set_checked(TrayMenuId::Quit, true).await;
    match result {
        Err(TrayHostError::NotCheckable(TrayMenuId::Quit)) => {}
        other => panic!("quit 不是复选项应被拒绝，实际 {:?}", other),
    }
    let error = host.set_checked(TrayMenuId::Quit, true).await.unwrap_err();
    assert!(error.to_string().contains("quit"), "{}", error);

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        dir.received_lines(1).is_empty(),
        "本地校验失败不应写入宿主 stdin: {:?}",
        dir.received_lines(1)
    );
    assert!(host.is_ready());
    host.shutdown().await;
}

#[tokio::test]
async fn write_timeout_loses_connection_and_reconnects_cleanly() {
    let dir = TestDir::new("host-write-timeout");
    dir.control("@1 freeze_stdin");
    let mut timing = fast_timing();
    timing.request_timeout = Duration::from_millis(150);
    timing.reconnect_backoff = vec![Duration::from_millis(150)];
    let host = start_fake(&dir, timing).await;
    let mut rx = host.subscribe();
    let first_pid = dir.starts()[0].pid;

    // 冻结 stdin 的宿主不会读取：反复写入恰好 65537 字节（含换行）的消息把管道彻底塞满。
    // 未能阻塞的尝试只表现为回执超时；一旦某次写入阻塞超时，连接被收回。
    let mut write_error = None;
    for attempt in 1..=8 {
        let id = format!("notify-{}", attempt);
        match host.notify(notification_at_line_limit(&id)).await {
            Err(TrayHostError::Write(error)) => {
                write_error = Some(error);
                break;
            }
            Err(TrayHostError::AckTimeout) => {
                assert!(host.is_ready(), "仅回执超时不应收回连接");
            }
            other => panic!("第 {} 次大消息尝试结果异常: {:?}", attempt, other),
        }
    }
    let write_error = write_error.expect("反复写满管道后应出现一次写入超时");
    assert_eq!(write_error.kind(), io::ErrorKind::TimedOut);
    assert!(!host.is_ready(), "写入超时后连接应立即标记失效");

    let reason = expect_unavailable_event(&mut rx).await;
    assert!(reason.contains("不再读取输入"), "{}", reason);
    wait_until(
        Duration::from_secs(2),
        "失效宿主进程应被结束",
        || !process_alive(first_pid),
    )
    .await;

    // 退避后重拉，新连接不受旧连接失效标记影响
    let (pid, _) = expect_ready_event(&mut rx).await;
    assert_ne!(pid, first_pid);
    assert!(host.is_ready());
    host.notify(notification("恢复", "新连接可用"))
        .await
        .unwrap();
    let lines = wait_for_received(&dir, 2, 1, EVENT_TIMEOUT).await;
    assert_eq!(
        lines.len(),
        1,
        "新连接只应收到重连后的请求: {:?}",
        lines.len()
    );
    let value: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(value["title"], "恢复");
    host.shutdown().await;
}

#[tokio::test]
async fn cancel_while_blocked_in_write_loses_connection_and_reconnects() {
    let dir = TestDir::new("host-cancel-write");
    dir.control("@1 freeze_stdin");
    let mut timing = fast_timing();
    timing.request_timeout = Duration::from_secs(3);
    timing.reconnect_backoff = vec![Duration::from_millis(200)];
    let host = start_fake(&dir, timing).await;
    let mut rx = host.subscribe();
    let first_pid = dir.starts()[0].pid;

    // 并发派出多条大消息把管道塞满：至少一条会真正阻塞在写入中，外层超时在写入期间取消它
    let mut tasks = Vec::new();
    for index in 0..4 {
        let request_host = host.clone();
        let notification = large_notification(60_000, &format!("取消{}", index));
        tasks.push(tokio::spawn(async move {
            tokio::time::timeout(
                Duration::from_millis(120),
                request_host.notify(notification),
            )
            .await
        }));
    }
    for task in tasks {
        let outcome = tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("被取消的请求应在限定时间内结束")
            .expect("取消任务异常");
        match outcome {
            Err(_elapsed) => {}
            Ok(Ok(())) => panic!("冻结 stdin 的宿主不应成功受理通知"),
            Ok(Err(_)) => {}
        }
    }
    assert!(!host.is_ready(), "写入进行中被取消应标记连接失效");

    let reason = expect_unavailable_event(&mut rx).await;
    assert!(reason.contains("写入没有完成"), "{}", reason);
    wait_until(
        Duration::from_secs(2),
        "取消写入后失效宿主应被结束",
        || !process_alive(first_pid),
    )
    .await;

    // 退避重拉后新连接可用
    let (_, _) = expect_ready_event(&mut rx).await;
    assert!(host.is_ready());
    host.notify(notification("恢复", "新连接")).await.unwrap();
    let lines = wait_for_received(&dir, 2, 1, EVENT_TIMEOUT).await;
    assert_eq!(lines.len(), 1);
    let value: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(value["title"], "恢复");
    host.shutdown().await;
}

#[tokio::test]
async fn cancel_after_write_completed_does_not_lose_connection() {
    let dir = TestDir::new("host-cancel-receipt");
    dir.control("@1 no_ack");
    let host = start_fake(&dir, fast_timing()).await;
    let mut rx = host.subscribe();

    // 小消息立刻写完，请求停在等回执；外层超时取消它
    let cancelled = tokio::time::timeout(
        Duration::from_millis(80),
        host.notify(notification("等回执", "正文")),
    )
    .await;
    assert!(cancelled.is_err(), "宿主未回执，外层超时应取消请求");
    assert!(host.is_ready(), "写入已完成，取消不应收回连接");

    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        matches!(rx.try_recv(), Err(TryRecvError::Empty)),
        "写入完成后的取消不应产生 Unavailable"
    );

    // 恢复回执能力后同一连接照常工作
    dir.control("@1 ack");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        host.notify(notification("恢复回执", "正文2")),
    )
    .await
    .expect("恢复回执后请求应完成");
    assert!(result.is_ok(), "{:?}", result);
    assert!(host.is_ready());
    let lines = dir.received_lines(1);
    assert_eq!(lines.len(), 2, "两次请求都应写入同一连接: {:?}", lines);
    assert!(lines[0].contains("等回执"));
    assert!(lines[1].contains("恢复回执"));
    host.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn closed_stdin_write_reports_broken_connection_reason() {
    let dir = TestDir::new("host-broken-pipe");
    // 启动时就关闭 stdin 读端，写端此后写入得到 EPIPE
    dir.control("@1 close_stdin");
    let mut timing = fast_timing();
    timing.reconnect_backoff = vec![Duration::from_secs(5)];
    let host = start_fake(&dir, timing).await;
    let mut rx = host.subscribe();

    // 并发用例 fork 子进程的短暂窗口可能继承本用例管道的读端，使首写被放进缓冲后只表现为
    // 回执超时；等该子进程 exec（CLOEXEC 关闭泄漏 fd）后再写一次即可得到断管。
    let mut write_error = None;
    for _ in 0..4 {
        match host.notify(notification("标题", "正文")).await {
            Err(TrayHostError::Write(error)) => {
                write_error = Some(error);
                break;
            }
            Err(TrayHostError::AckTimeout) => {
                assert!(host.is_ready(), "仅回执超时不应收回连接");
            }
            other => panic!("向已关闭 stdin 写入应失败，实际 {:?}", other),
        }
    }
    let error = write_error.expect("重试后应向已关闭的 stdin 写入失败");
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert!(!host.is_ready());

    let reason = expect_unavailable_event(&mut rx).await;
    assert!(reason.contains("连接已断开"), "{}", reason);
    host.shutdown().await;
}

#[tokio::test]
async fn reconnect_ready_pid_matches_second_start_record_config_path() {
    let dir = TestDir::new("host-launch-args");
    let host = start_fake(&dir, fast_timing()).await;
    let mut rx = host.subscribe();
    let expected_config = std::path::absolute(dir.config_path()).unwrap();

    dir.control("@1 exit 1");
    let _ = expect_unavailable_event(&mut rx).await;
    let (pid, _) = expect_ready_event(&mut rx).await;
    let starts = wait_for_started(&dir, 2, EVENT_TIMEOUT).await;
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0].config, expected_config.to_string_lossy());
    assert_eq!(starts[1].config, expected_config.to_string_lossy());
    assert_eq!(pid, starts[1].pid);
    host.shutdown().await;
}

#[tokio::test]
async fn failure_during_replay_reports_unavailable_without_ready_first() {
    let dir = TestDir::new("host-replay-failure");
    // 第 2 代回执被关掉：重放写入成功后停在等回执，此时宿主退出使本轮重放失败
    dir.control("@2 no_ack_update");
    let mut timing = fast_timing();
    timing.reconnect_backoff = vec![Duration::from_millis(80)];
    let host = start_fake(&dir, timing).await;
    let mut rx = host.subscribe();

    host.set_checked(TrayMenuId::BleService, true)
        .await
        .unwrap();
    dir.control("@1 exit 1");
    let _ = expect_unavailable_event(&mut rx).await;

    // 第 2 代重放第一条已写入，但回执永远不会来；此时宿主退出，重放中断
    let lines = wait_for_received(&dir, 2, 1, EVENT_TIMEOUT).await;
    assert_eq!(
        lines[0],
        r#"{"type":"update","id":"ble_service","checked":true}"#
    );
    dir.control("@2 exit 1");

    // 事件流必须先出现 Unavailable，不能提前为第 2 代发出 Ready
    let reason = expect_unavailable_event(&mut rx).await;
    assert!(reason.contains('1'), "退出原因应包含退出码: {}", reason);
    assert_eq!(dir.starts().len(), 2);
    assert!(!host.is_ready());

    // 第 3 代重放成功后才发出 Ready
    let (pid, _) = expect_ready_event(&mut rx).await;
    let starts = wait_for_started(&dir, 3, EVENT_TIMEOUT).await;
    assert_eq!(pid, starts[2].pid);
    assert_eq!(
        dir.received_lines(3),
        vec![r#"{"type":"update","id":"ble_service","checked":true}"#]
    );
    assert!(host.is_ready());
    host.shutdown().await;
}

#[tokio::test]
async fn stale_ack_from_previous_host_does_not_complete_new_connection_request() {
    let dir = TestDir::new("host-stale-ack");
    // 第 1 代拉起一个继承 stdout 的子进程，延时 3.2 秒后写出与新连接请求同 id 的回执；
    // 父进程退出后该子进程仍占着旧 stdout 管道，旧连接的读取任务会晚于新连接就绪才读到它
    dir.control(r#"@1 late_ack_child 3200 {"type":"ack","ref":"update","id":"autostart"}"#);
    // 第 2 代不回 update 回执，让新连接上的请求保持挂起，便于观察迟到回执是否误命中
    dir.control("@2 no_ack_update");
    let mut timing = fast_timing();
    timing.request_timeout = Duration::from_secs(5);
    timing.reconnect_backoff = vec![Duration::from_millis(60)];
    let host = start_fake(&dir, timing).await;
    let mut rx = host.subscribe();

    dir.control("@1 exit 1");
    // 旧 stdout 被孙进程占着，drain_output 等到 2 秒上限后才结束
    let _ = expect_unavailable_event(&mut rx).await;
    let (_, _) = expect_ready_event(&mut rx).await;
    assert_eq!(dir.starts().len(), 2);
    assert!(host.is_ready());

    let request_host = host.clone();
    let request =
        tokio::spawn(async move { request_host.set_checked(TrayMenuId::Autostart, true).await });
    let lines = wait_for_received(&dir, 2, 1, EVENT_TIMEOUT).await;
    assert_eq!(
        lines[0],
        r#"{"type":"update","id":"autostart","checked":true}"#
    );

    // 等到旧连接孙进程写出迟到回执之后
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(
        !request.is_finished(),
        "上一个宿主连接上的迟到回执不应完成新连接上的请求"
    );

    // 新连接自己的回执才会完成请求
    dir.control(r#"@2 stdout_raw {"type":"ack","ref":"update","id":"autostart"}"#);
    let result = tokio::time::timeout(Duration::from_secs(2), request)
        .await
        .expect("新连接回执应完成请求")
        .expect("请求任务异常");
    assert!(result.is_ok(), "{:?}", result);
    assert!(host.is_ready());
    host.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn launch_passes_aumid_option_to_host() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TestDir::new("host-aumid-args");
    let script = dir.path().join("host.sh");
    let args_file = dir.path().join("args.txt");
    let script_body = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\necho '{{\"type\":\"ready\",\"pid\":1,\"protocol\":3}}'\ncat >/dev/null\n",
        args_file.display()
    );
    std::fs::write(&script, script_body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let host = ble_notification_sync_web::tray_host::TrayHost::start_with_timing(
        TrayHostLaunch {
            host_path: script,
            config_path: dir.config_path(),
            aumid: Some("com.ble-notification-sync-st.desktop".to_string()),
        },
        fast_timing(),
    )
    .await
    .expect("脚本宿主应就绪");

    let args = std::fs::read_to_string(&args_file).expect("脚本应写出启动参数");
    let args: Vec<&str> = args.lines().collect();
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--aumid", "com.ble-notification-sync-st.desktop"]),
        "启动参数应包含 --aumid 及其值，实际: {:?}",
        args
    );
    assert!(args.contains(&"--config"), "启动参数应包含 --config，实际: {:?}", args);
    host.shutdown().await;
}
