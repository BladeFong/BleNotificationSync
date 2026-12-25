#![allow(dead_code)]

//! core 集成测试共用夹具
//!
//! 配置目录在每次调用时读取环境变量（非 Windows 读 `HOME`，Windows 读 `APPDATA`），
//! 环境变量是进程级的而用例并行执行，所以会落盘或依赖初始配置的用例都先取得
//! `IsolatedConfigDir`，把目录指向一次性临时路径并串行执行，绝不触碰真实用户配置。

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use ble_notification_core::{CoreEvent, CoreHandle, Notifier, NotifyLog};
use tokio::sync::broadcast::{self, Receiver};

/// 决定配置目录位置的环境变量
const CONFIG_ROOT_VAR: &str = if cfg!(windows) { "APPDATA" } else { "HOME" };

static ENV_LOCK: Mutex<()> = Mutex::new(());
static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 隔离的配置目录：取得环境锁，把配置根环境变量指向临时目录，释放时还原并清理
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
            "ble-core-test-{}-{}",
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

    /// 核心实际读写的配置目录；路径规则在此独立书写，不用被测的 `config::config_dir()`
    pub fn config_dir(&self) -> PathBuf {
        if cfg!(windows) {
            self.root.join("ble-notification-sync")
        } else {
            self.root.join(".config").join("ble-notification-sync")
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir().join("config.json")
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

/// 记录调用参数的通知出口：只验证核心交出了什么，不弹真实系统通知
#[derive(Default)]
pub struct RecordingNotifier {
    pub calls: Mutex<Vec<Notification>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub body: String,
    pub package: Option<String>,
}

impl Notifier for RecordingNotifier {
    fn send(&self, _log: NotifyLog, title: &str, body: &str, package: Option<&str>) {
        self.calls.lock().unwrap().push(Notification {
            title: title.to_string(),
            body: body.to_string(),
            package: package.map(str::to_string),
        });
    }
}

/// 只入队、从不调度的异步运行时：`start_service` 拉起的真实 BLE 任务依赖蓝牙硬件，
/// 结果随环境而变；这里验证的是状态机与事件序列，所以不让该任务获得执行机会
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

/// 带订阅者的测试核心
pub struct TestCore {
    pub env: IsolatedConfigDir,
    pub notifier: Arc<RecordingNotifier>,
    pub core: CoreHandle,
    pub rx: Receiver<CoreEvent>,
    _runtime: ParkedRuntime,
}

impl TestCore {
    /// `config_json` 在核心构造前写入隔离目录，用于预置初始配置
    pub fn new(config_json: Option<&str>) -> Self {
        let env = IsolatedConfigDir::acquire();
        if let Some(json) = config_json {
            std::fs::create_dir_all(env.config_dir()).unwrap();
            std::fs::write(env.config_file(), json).unwrap();
        }
        let runtime = ParkedRuntime::new();
        let notifier = Arc::new(RecordingNotifier::default());
        let core = CoreHandle::new(notifier.clone(), runtime.handle());
        let rx = core.events().subscribe();
        Self {
            env,
            notifier,
            core,
            rx,
            _runtime: runtime,
        }
    }

    /// 取走订阅以来收到的全部事件
    pub fn take_events(&mut self) -> Vec<CoreEvent> {
        drain(&mut self.rx)
    }

    /// 取走全部事件，并要求它们都是日志行
    pub fn take_logs(&mut self) -> Vec<String> {
        self.take_events()
            .into_iter()
            .map(|event| match event {
                CoreEvent::Log(message) => message,
                other => panic!("期望日志事件，实际 {:?}", other),
            })
            .collect()
    }
}

pub fn drain(rx: &mut Receiver<CoreEvent>) -> Vec<CoreEvent> {
    let mut events = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(event) => events.push(event),
            Err(broadcast::error::TryRecvError::Empty) => break,
            Err(other) => panic!("事件总线状态异常: {:?}", other),
        }
    }
    events
}
