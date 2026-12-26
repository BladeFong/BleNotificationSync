//! `app` 模块的启动组件：单实例与地址文件、访问令牌与控制台地址、宿主路径、
//! 菜单勾选态读取与回写、菜单点击分派与阻塞调用。

mod common;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ble_notification_core::{CoreHandle, Notifier, NotifyLog};
use ble_notification_sync_web::app::{
    self, acquire_instance, apply_menu_checks, console_url, current_menu_checks, generate_token,
    handle_menu_click, initial_menu_checks, read_console_url, remove_console_url,
    sync_menu_checks, tray_host_path_from, wait_for_console_url, write_console_url, Instance,
    MenuOutcome, EXISTING_URL_WAIT_TIMEOUT, TRAY_HOST_ENV, TRAY_HOST_FILE_NAME, URL_FILE_NAME,
};
use ble_notification_sync_web::tray_config::TrayMenuChecks;
use ble_notification_sync_web::tray_menu::TrayMenuId;
use common::{
    fast_timing, start_fake, wait_for_received, AutostartGuard, IsolatedHome, TestDir,
    EVENT_TIMEOUT,
};
use serde_json::Value;

struct NoopNotifier;

impl Notifier for NoopNotifier {
    fn send(&self, _log: NotifyLog, _title: &str, _body: &str, _package: Option<&str>) {}
}

/// 只入队、从不调度的异步运行时：核心启动 BLE 服务时拉起的真实蓝牙任务不会执行，
/// 状态变化完全由核心状态机决定，不依赖蓝牙硬件
struct ParkedRuntime(Option<tokio::runtime::Runtime>);

impl ParkedRuntime {
    fn new() -> Self {
        Self(Some(
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("创建停泊运行时失败"),
        ))
    }

    fn handle(&self) -> tokio::runtime::Handle {
        self.0.as_ref().expect("停泊运行时仍存活").handle().clone()
    }
}

impl Drop for ParkedRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// 更新消息的期望 JSON 行
fn update_line(id: &str, checked: bool) -> String {
    format!(r#"{{"type":"update","id":"{}","checked":{}}}"#, id, checked)
}

// ── 单实例与地址文件 ──

#[test]
fn acquire_instance_creates_directory_cleans_stale_url_and_releases_on_drop() {
    let dir = TestDir::new("app-instance");
    let fresh_config_dir = dir.path().join("fresh").join("config");
    let Instance::Primary(lock) =
        acquire_instance(&fresh_config_dir).expect("配置目录不存在时应创建并获取锁")
    else {
        panic!("首次获取应返回 Primary");
    };
    assert!(fresh_config_dir.join(app::LOCK_FILE_NAME).is_file());
    assert_eq!(lock.url_path(), fresh_config_dir.join(URL_FILE_NAME));
    drop(lock);

    let config_dir = dir.path().join("config");
    let lock_file = config_dir.join(app::LOCK_FILE_NAME);
    let url_file = config_dir.join(URL_FILE_NAME);
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(&url_file, "http://127.0.0.1:1/?token=stale").unwrap();

    let Instance::Primary(lock) = acquire_instance(&config_dir).unwrap() else {
        panic!("无实例持锁时应返回 Primary");
    };
    assert!(lock_file.is_file());
    assert_eq!(lock.url_path(), url_file.as_path());
    assert!(!url_file.exists(), "首次获取应清理上次残留的地址文件");

    lock.write_url("http://127.0.0.1:4567/?token=primary").unwrap();
    assert_eq!(
        read_console_url(&url_file).unwrap(),
        "http://127.0.0.1:4567/?token=primary"
    );

    // 同进程另开文件描述符拿不到锁：说明已运行实例存在，且不会删除地址文件
    match acquire_instance(&config_dir).unwrap() {
        Instance::Existing(path) => assert_eq!(path, url_file),
        Instance::Primary(_) => panic!("已有实例持锁时第二次获取应返回 Existing"),
    }
    assert!(url_file.exists(), "第二次获取不应改动地址文件");

    lock.remove_url().unwrap();
    assert!(!url_file.exists());
    lock.remove_url().unwrap();
    assert!(!url_file.exists());

    lock.write_url("http://127.0.0.1:4567/?token=again").unwrap();
    drop(lock);
    assert!(!url_file.exists(), "主实例释放时应删除地址文件");

    // 释放后可再次成为主实例；上一次残留的地址文件会在就绪前清掉
    fs::write(&url_file, "http://127.0.0.1:9/?token=leftover").unwrap();
    let Instance::Primary(lock) = acquire_instance(&config_dir).unwrap() else {
        panic!("释放后应能再次获取锁");
    };
    assert!(!url_file.exists());
    drop(lock);
}

#[test]
fn write_console_url_creates_parents_overwrites_and_restricts_permissions() {
    let dir = TestDir::new("app-url-write");
    let path = dir.path().join("nested").join("config").join(URL_FILE_NAME);

    write_console_url(&path, "http://127.0.0.1:1000/?token=first").unwrap();
    assert_eq!(
        read_console_url(&path).unwrap(),
        "http://127.0.0.1:1000/?token=first"
    );

    // 覆盖为更短内容必须截断旧内容
    write_console_url(&path, "http://127.0.0.1:2/?token=b").unwrap();
    assert_eq!(
        read_console_url(&path).unwrap(),
        "http://127.0.0.1:2/?token=b"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "新建地址文件权限应为 0600");

        // 原本已存在且权限宽松的文件在覆盖后也要收紧
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write_console_url(&path, "http://127.0.0.1:3/?token=c").unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "覆盖已有地址文件后权限应收紧为 0600");
    }
}

#[test]
fn read_console_url_trims_whitespace_and_rejects_empty_or_missing() {
    let dir = TestDir::new("app-url-read");
    let path = dir.path().join(URL_FILE_NAME);

    fs::write(&path, "  http://127.0.0.1:9000/?token=trimmed \r\n").unwrap();
    assert_eq!(
        read_console_url(&path).unwrap(),
        "http://127.0.0.1:9000/?token=trimmed"
    );

    fs::write(&path, " \n\t ").unwrap();
    let error = read_console_url(&path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert!(error.to_string().contains("为空"), "{}", error);

    let missing = dir.path().join("missing.url");
    assert_eq!(read_console_url(&missing).unwrap_err().kind(), ErrorKind::NotFound);

    // 删除不存在文件视为已清理；删除存在文件后确实不在
    remove_console_url(&missing).unwrap();
    write_console_url(&path, "http://127.0.0.1:1/?token=x").unwrap();
    remove_console_url(&path).unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn wait_for_console_url_returns_existing_file_immediately() {
    let dir = TestDir::new("app-wait-existing");
    let path = dir.path().join(URL_FILE_NAME);
    write_console_url(&path, "http://127.0.0.1:4321/?token=ready").unwrap();

    let started = Instant::now();
    let url = wait_for_console_url(&path).await.unwrap();
    assert_eq!(url, "http://127.0.0.1:4321/?token=ready");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "文件已存在时不应等待: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn wait_for_console_url_polls_until_file_appears() {
    let dir = TestDir::new("app-wait-poll");
    let path = dir.path().join(URL_FILE_NAME);
    let writer_path = path.clone();
    let writer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        write_console_url(&writer_path, "http://127.0.0.1:4321/?token=late").unwrap();
    });

    let started = Instant::now();
    let url = wait_for_console_url(&path).await.unwrap();
    assert_eq!(url, "http://127.0.0.1:4321/?token=late");
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "文件出现前应轮询等待: {:?}",
        started.elapsed()
    );
    writer.await.unwrap();
}

#[tokio::test]
async fn wait_for_console_url_times_out_with_last_error() {
    let dir = TestDir::new("app-wait-timeout");
    let path = dir.path().join(URL_FILE_NAME);

    let started = Instant::now();
    let error = wait_for_console_url(&path).await.unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    let text = error.to_string();
    assert!(
        text.contains("等待已运行实例的控制台地址文件超时"),
        "{}",
        text
    );
    assert!(text.contains("15s"), "超时信息应包含等待上限: {}", text);
    assert!(
        text.contains("No such file") || text.contains("os error"),
        "超时信息应附带最后一次读取错误: {}",
        text
    );
    assert!(
        elapsed >= EXISTING_URL_WAIT_TIMEOUT,
        "应至少等待完整超时上限: {:?}",
        elapsed
    );
    assert!(
        elapsed < EXISTING_URL_WAIT_TIMEOUT + Duration::from_secs(5),
        "超时后应尽快返回: {:?}",
        elapsed
    );
}

// ── 令牌与控制台地址 ──

#[test]
fn generate_token_is_64_lowercase_hex_and_varies() {
    let tokens: Vec<String> = (0..32).map(|_| generate_token()).collect();
    for token in &tokens {
        assert_eq!(token.len(), 64, "令牌应为 32 字节的十六进制串: {}", token);
        assert!(
            token
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
            "令牌应为小写十六进制: {}",
            token
        );
    }
    let unique: BTreeSet<&String> = tokens.iter().collect();
    assert_eq!(unique.len(), tokens.len(), "多次生成的令牌不应重复");
}

#[test]
fn console_url_formats_loopback_with_token_query() {
    assert_eq!(
        console_url(8080, "abc123"),
        "http://127.0.0.1:8080/?token=abc123"
    );
    assert_eq!(console_url(0, ""), "http://127.0.0.1:0/?token=");
}

// ── 宿主路径解析 ──

#[test]
fn tray_host_path_from_uses_exe_directory_and_override() {
    let dir = std::env::temp_dir().join("ble-web-host-path");
    let exe = dir.join("ble-notification-sync-web");
    let expected_default = dir.join(TRAY_HOST_FILE_NAME);

    assert_eq!(tray_host_path_from(&exe, None), expected_default);
    assert_eq!(
        tray_host_path_from(&exe, Some(OsStr::new(""))),
        expected_default,
        "空覆盖应被忽略"
    );

    let custom = dir.join("custom").join("my-tray-host");
    assert_eq!(tray_host_path_from(&exe, Some(custom.as_os_str())), custom);

    #[cfg(windows)]
    let root = Path::new("C:\\");
    #[cfg(not(windows))]
    let root = Path::new("/");
    assert_eq!(
        tray_host_path_from(root, None),
        PathBuf::from(TRAY_HOST_FILE_NAME),
        "当前路径没有父目录时退回裸文件名"
    );

    let expected_name = if cfg!(windows) {
        "simple-tray-host.bin"
    } else {
        "simple-tray-host"
    };
    assert_eq!(TRAY_HOST_FILE_NAME, expected_name);
}

static TRAY_HOST_ENV_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn tray_host_path_reads_override_env_and_ignores_empty_override() {
    let _guard = TRAY_HOST_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let previous = std::env::var_os(TRAY_HOST_ENV);
    let current_exe = std::env::current_exe().unwrap();
    let default_path = tray_host_path_from(&current_exe, None);

    std::env::remove_var(TRAY_HOST_ENV);
    assert_eq!(app::tray_host_path().unwrap(), default_path);

    let override_path = std::env::temp_dir().join("custom-tray-host-from-env.exe");
    std::env::set_var(TRAY_HOST_ENV, &override_path);
    assert_eq!(app::tray_host_path().unwrap(), override_path);

    std::env::set_var(TRAY_HOST_ENV, "");
    assert_eq!(app::tray_host_path().unwrap(), default_path);

    match previous {
        Some(value) => std::env::set_var(TRAY_HOST_ENV, value),
        None => std::env::remove_var(TRAY_HOST_ENV),
    }
}

// ── 菜单勾选态读取与回写 ──

fn write_config(home: &IsolatedHome, content: &str) {
    fs::create_dir_all(home.config_dir()).expect("创建隔离配置目录失败");
    fs::write(home.config_file(), content).expect("写入隔离配置失败");
}

#[tokio::test]
async fn initial_menu_checks_reads_persisted_silent_mode_and_autostart() {
    let home = IsolatedHome::acquire("app-initial-checks");
    let autostart = AutostartGuard::acquire("app-initial-checks");
    autostart.set_query_present(false);
    write_config(&home, r#"{"silent_mode": true}"#);

    let checks = initial_menu_checks().await;
    assert_eq!(
        checks,
        TrayMenuChecks {
            service_running: false,
            autostart: false,
            silent: true,
        }
    );

    // 配置损坏时按默认值（非静默）处理
    write_config(&home, "{ not json");
    let checks = initial_menu_checks().await;
    assert_eq!(
        checks,
        TrayMenuChecks {
            service_running: false,
            autostart: false,
            silent: false,
        }
    );

    #[cfg(windows)]
    {
        autostart.set_query_present(true);
        write_config(&home, r#"{"silent_mode": true}"#);
        let checks = initial_menu_checks().await;
        assert_eq!(
            checks,
            TrayMenuChecks {
                service_running: false,
                autostart: true,
                silent: true,
            }
        );
        autostart.set_query_present(false);
    }
}

#[tokio::test]
async fn current_menu_checks_tracks_core_service_and_silent_switch() {
    let home = IsolatedHome::acquire("app-current-checks");
    let autostart = AutostartGuard::acquire("app-current-checks");
    autostart.set_query_present(false);
    write_config(&home, r#"{"silent_mode": true}"#);

    let parked = ParkedRuntime::new();
    let core = CoreHandle::new(Arc::new(NoopNotifier), parked.handle());

    let checks = current_menu_checks(&core).await;
    assert_eq!(
        checks,
        TrayMenuChecks {
            service_running: false,
            autostart: false,
            silent: true,
        }
    );

    core.start_service().expect("未运行时应能启动");
    core.set_silent_mode(false).expect("关闭静默模式应成功");
    let checks = current_menu_checks(&core).await;
    assert_eq!(
        checks,
        TrayMenuChecks {
            service_running: true,
            autostart: false,
            silent: false,
        }
    );
}

#[tokio::test]
async fn apply_menu_checks_continues_after_single_item_failure() {
    let dir = TestDir::new("app-apply-checks-partial-failure");
    // 只关闭 ble_service 的回执：第一项回写超时，后续项仍应继续写入并成功
    dir.control("@1 no_ack_id ble_service");
    let host = start_fake(&dir, fast_timing()).await;

    let checks = TrayMenuChecks {
        service_running: true,
        autostart: false,
        silent: true,
    };
    let started = Instant::now();
    apply_menu_checks(&host, checks).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(300),
        "第一项应等待回执超时: {:?}",
        elapsed
    );

    let lines = wait_for_received(&dir, 1, 3, EVENT_TIMEOUT).await;
    assert_eq!(
        lines,
        vec![
            update_line("ble_service", true),
            update_line("autostart", false),
            update_line("silent", true),
        ],
        "单项失败不应中断其余项，且顺序按菜单顺序"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn sync_menu_checks_writes_current_core_state_in_menu_order() {
    let home = IsolatedHome::acquire("app-sync-checks");
    let autostart = AutostartGuard::acquire("app-sync-checks");
    autostart.set_query_present(false);
    write_config(&home, r#"{"silent_mode": true}"#);
    let parked = ParkedRuntime::new();
    let core = CoreHandle::new(Arc::new(NoopNotifier), parked.handle());

    let dir = TestDir::new("app-sync-checks");
    let host = start_fake(&dir, fast_timing()).await;

    sync_menu_checks(&host, &core).await;
    let lines = wait_for_received(&dir, 1, 3, EVENT_TIMEOUT).await;
    assert_eq!(
        lines,
        vec![
            update_line("ble_service", false),
            update_line("autostart", false),
            update_line("silent", true),
        ]
    );
    host.shutdown().await;
}

// ── 菜单点击分派 ──

#[tokio::test]
async fn click_ble_service_with_host_checked_state_writes_back_actual_state() {
    let _home = IsolatedHome::acquire("app-click-ble-state");
    let parked = ParkedRuntime::new();
    let core = CoreHandle::new(Arc::new(NoopNotifier), parked.handle());
    let mut events = core.events().subscribe();
    let dir = TestDir::new("app-click-ble-state");
    let host = start_fake(&dir, fast_timing()).await;

    let outcome = handle_menu_click(&host, &core, TrayMenuId::BleService, Some(true)).await;
    assert_eq!(outcome, MenuOutcome::Continue);
    assert!(core.is_service_running());
    let lines = wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;
    assert_eq!(lines[0], update_line("ble_service", true));
    while events.try_recv().is_ok() {}

    // 核心已在运行：宿主再次携带 true 不应重新触发状态事件，但仍回写实际状态纠正宿主
    let outcome = handle_menu_click(&host, &core, TrayMenuId::BleService, Some(true)).await;
    assert_eq!(outcome, MenuOutcome::Continue);
    assert!(core.is_service_running());
    assert!(
        events.try_recv().is_err(),
        "已处于目标状态时不应再发出启动事件"
    );
    let lines = wait_for_received(&dir, 1, 2, EVENT_TIMEOUT).await;
    assert_eq!(lines[1], update_line("ble_service", true));

    let outcome = handle_menu_click(&host, &core, TrayMenuId::BleService, Some(false)).await;
    assert_eq!(outcome, MenuOutcome::Continue);
    assert!(!core.is_service_running());
    let lines = wait_for_received(&dir, 1, 3, EVENT_TIMEOUT).await;
    assert_eq!(lines[2], update_line("ble_service", false));
    host.shutdown().await;
}

#[tokio::test]
async fn click_ble_service_without_checked_toggles_and_writes_actual_state() {
    let _home = IsolatedHome::acquire("app-click-ble-toggle");
    let parked = ParkedRuntime::new();
    let core = CoreHandle::new(Arc::new(NoopNotifier), parked.handle());
    let dir = TestDir::new("app-click-ble-toggle");
    let host = start_fake(&dir, fast_timing()).await;

    let outcome = handle_menu_click(&host, &core, TrayMenuId::BleService, None).await;
    assert_eq!(outcome, MenuOutcome::Continue);
    assert!(core.is_service_running(), "未携带勾选态时按当前状态取反");
    let lines = wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;
    assert_eq!(lines[0], update_line("ble_service", true));

    let outcome = handle_menu_click(&host, &core, TrayMenuId::BleService, None).await;
    assert_eq!(outcome, MenuOutcome::Continue);
    assert!(!core.is_service_running());
    let lines = wait_for_received(&dir, 1, 2, EVENT_TIMEOUT).await;
    assert_eq!(lines[1], update_line("ble_service", false));
    host.shutdown().await;
}

#[tokio::test]
async fn click_silent_toggles_mode_persists_and_writes_actual_state() {
    let home = IsolatedHome::acquire("app-click-silent");
    let parked = ParkedRuntime::new();
    let core = CoreHandle::new(Arc::new(NoopNotifier), parked.handle());
    let dir = TestDir::new("app-click-silent");
    let host = start_fake(&dir, fast_timing()).await;

    let outcome = handle_menu_click(&host, &core, TrayMenuId::Silent, Some(true)).await;
    assert_eq!(outcome, MenuOutcome::Continue);
    assert_eq!(core.silent_mode(), Ok(true));
    let lines = wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;
    assert_eq!(lines[0], update_line("silent", true));
    let config: Value =
        serde_json::from_str(&fs::read_to_string(home.config_file()).unwrap()).unwrap();
    assert_eq!(config["silent_mode"], Value::Bool(true));

    let outcome = handle_menu_click(&host, &core, TrayMenuId::Silent, Some(false)).await;
    assert_eq!(outcome, MenuOutcome::Continue);
    assert_eq!(core.silent_mode(), Ok(false));
    let lines = wait_for_received(&dir, 1, 2, EVENT_TIMEOUT).await;
    assert_eq!(lines[1], update_line("silent", false));
    let config: Value =
        serde_json::from_str(&fs::read_to_string(home.config_file()).unwrap()).unwrap();
    assert_eq!(config["silent_mode"], Value::Bool(false));
    host.shutdown().await;
}

#[cfg(not(windows))]
#[tokio::test]
async fn click_autostart_writes_actual_state_after_toggle_failure() {
    let _home = IsolatedHome::acquire("app-click-autostart-fail");
    let _autostart = AutostartGuard::acquire("app-click-autostart-fail");
    let parked = ParkedRuntime::new();
    let core = CoreHandle::new(Arc::new(NoopNotifier), parked.handle());
    let mut events = core.events().subscribe();
    let dir = TestDir::new("app-click-autostart-fail");
    let host = start_fake(&dir, fast_timing()).await;

    let outcome = handle_menu_click(&host, &core, TrayMenuId::Autostart, Some(true)).await;
    assert_eq!(outcome, MenuOutcome::Continue);

    // 非 Windows 上自启动不可用：切换失败应回写切换前的实际状态 false
    let lines = wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;
    assert_eq!(lines[0], update_line("autostart", false));

    let mut logs = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let ble_notification_core::CoreEvent::Log(message) = event {
            logs.push(message);
        }
    }
    assert!(
        logs.iter().any(|line| line.starts_with("设置失败：")),
        "切换失败应记录日志: {:?}",
        logs
    );
    host.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn click_autostart_writes_actual_state_and_calls_reg() {
    let _home = IsolatedHome::acquire("app-click-autostart");
    let autostart = AutostartGuard::acquire("app-click-autostart");
    autostart.set_query_present(false);
    autostart.set_write_fail(false);
    let parked = ParkedRuntime::new();
    let core = CoreHandle::new(Arc::new(NoopNotifier), parked.handle());
    let dir = TestDir::new("app-click-autostart");
    let host = start_fake(&dir, fast_timing()).await;

    // 未开启 -> 开启成功 -> 回写 true
    let outcome = handle_menu_click(&host, &core, TrayMenuId::Autostart, Some(true)).await;
    assert_eq!(outcome, MenuOutcome::Continue);
    let lines = wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;
    assert_eq!(lines[0], update_line("autostart", true));
    let calls = autostart.reg_calls();
    assert!(calls.iter().any(|call| call.starts_with("query")), "{:?}", calls);
    assert!(calls.iter().any(|call| call.starts_with("add")), "{:?}", calls);

    // 已开启 -> 关闭成功 -> 回写 false
    autostart.set_query_present(true);
    let outcome = handle_menu_click(&host, &core, TrayMenuId::Autostart, Some(false)).await;
    assert_eq!(outcome, MenuOutcome::Continue);
    let lines = wait_for_received(&dir, 1, 2, EVENT_TIMEOUT).await;
    assert_eq!(lines[1], update_line("autostart", false));
    let calls = autostart.reg_calls();
    assert!(calls.iter().any(|call| call.starts_with("delete")), "{:?}", calls);

    // 写入失败 -> 回写切换前实际状态 false
    autostart.set_query_present(false);
    autostart.set_write_fail(true);
    let outcome = handle_menu_click(&host, &core, TrayMenuId::Autostart, Some(true)).await;
    assert_eq!(outcome, MenuOutcome::Continue);
    let lines = wait_for_received(&dir, 1, 3, EVENT_TIMEOUT).await;
    assert_eq!(lines[2], update_line("autostart", false));
    host.shutdown().await;
}

#[tokio::test]
async fn click_quit_returns_quit_without_writing_tray_or_changing_core() {
    let _home = IsolatedHome::acquire("app-click-quit");
    let parked = ParkedRuntime::new();
    let core = CoreHandle::new(Arc::new(NoopNotifier), parked.handle());
    let dir = TestDir::new("app-click-quit");
    let host = start_fake(&dir, fast_timing()).await;

    let outcome = handle_menu_click(&host, &core, TrayMenuId::Quit, None).await;
    assert_eq!(outcome, MenuOutcome::Quit);
    assert!(!core.is_service_running());
    assert_eq!(core.silent_mode(), Ok(false));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        dir.received_lines(1).is_empty(),
        "退出项不应回写任何菜单勾选态: {:?}",
        dir.received_lines(1)
    );
    host.shutdown().await;
}

// ── AppUserModelID 传参判定 ──

#[test]
fn host_aumid_only_when_aumid_registered() {
    assert_eq!(
        app::host_aumid(true),
        Some("com.ble-notification-sync-st.desktop".to_string())
    );
    assert_eq!(app::host_aumid(false), None);
    assert_eq!(
        app::APP_USER_MODEL_ID,
        "com.ble-notification-sync-st.desktop"
    );

    #[cfg(not(windows))]
    assert_eq!(
        app::query_host_aumid(),
        None,
        "非 Windows 平台不启用 WinRT Toast"
    );
}
