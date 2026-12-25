//! 单元测试共用夹具：隔离的配置目录、记录型通知出口与不建窗口的测试应用。
//!
//! 本文件只在 `cfg(test)` 下编译，不参与任何发布构建。

#![allow(dead_code)]

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::MutexGuard;

use ble_notification_core::{Notifier, NotifyLog};
use tauri::Listener;

/// 决定配置目录位置的环境变量
const CONFIG_ROOT_VAR: &str = if cfg!(windows) { "APPDATA" } else { "HOME" };

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 不弹任何系统通知的通知出口
pub struct NoopNotifier;

impl Notifier for NoopNotifier {
    fn send(&self, _log: NotifyLog, _title: &str, _body: &str, _package: Option<&str>) {}
}

/// 隔离的配置目录：把配置根环境变量指向一次性临时目录，释放时还原并清理。
/// 环境变量是进程级的而用例并行执行，持有期间其他用例不得改配置目录
pub struct IsolatedConfigDir {
    root: PathBuf,
    previous: Option<OsString>,
    /// 必须最后释放：环境变量还原、临时目录删除完成后才轮到下一个用例
    _env_lock: MutexGuard<'static, ()>,
}

impl IsolatedConfigDir {
    pub fn acquire() -> Self {
        let env_lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!(
            "ble-shell-test-{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时配置根目录失败");

        let previous = std::env::var_os(CONFIG_ROOT_VAR);
        std::env::set_var(CONFIG_ROOT_VAR, &root);

        Self {
            root,
            previous,
            _env_lock: env_lock,
        }
    }
}

impl Drop for IsolatedConfigDir {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var(CONFIG_ROOT_VAR, value),
            None => std::env::remove_var(CONFIG_ROOT_VAR),
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// 只入队、从不调度的异步运行时：`start_service` 拉起的真实 BLE 任务依赖蓝牙硬件，
/// 结果随环境而变；单元测试验证的是状态机与事件序列，所以不让该任务获得执行机会
pub struct ParkedRuntime(tokio::runtime::Runtime);

impl ParkedRuntime {
    pub fn new() -> Self {
        Self(
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("创建测试运行时失败"),
        )
    }

    pub fn handle(&self) -> tokio::runtime::Handle {
        self.0.handle().clone()
    }
}

/// 构造不建窗口的 Wry 应用，并托管 `AppState`。
///
/// 命令、菜单分派与事件转发都绑定 `tauri::AppHandle`（Wry 运行时），
/// `tauri::test` 的 MockRuntime 给不出这个类型；这里不触发窗口创建，
/// 调用前须用 [`can_create_wry_app`] 判断环境是否满足前提
pub fn headless_app() -> tauri::App {
    tauri::Builder::default()
        .any_thread()
        .manage(crate::AppState::new())
        .build(tauri::generate_context!())
        .expect("构建无窗口的测试应用失败")
}

/// 当前环境能否创建 Wry 应用：创建事件循环时就会初始化 GUI 后端，
/// Linux 上需要显示服务（`DISPLAY` 或 `WAYLAND_DISPLAY`），Windows 没有这个前提
pub fn can_create_wry_app() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// 订阅某个前端事件，并经通道交出其 JSON 载荷
pub fn record_payloads(
    app_handle: &tauri::AppHandle,
    event: &'static str,
) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    app_handle.listen(event, move |event| {
        let _ = tx.send(event.payload().to_string());
    });
    rx
}
