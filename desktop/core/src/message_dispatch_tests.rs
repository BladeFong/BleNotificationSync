//! 整帧消息进入核心后的分派：按帧类型路由到各处理函数，非法载荷在产生副作用前被拦下。
//!
//! 注册成功与通知解密两条路径都要读系统凭据库，这里只覆盖它们之前的校验分支。
//! 协议模块与 `ble::handle_full_message` 在公开面收窄后只对 crate 内部可见，
//! 本组用例作为 `ble` 的内部单元测试保留原有覆盖。

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::broadcast::Receiver;

use crate::{ble, protocol, CoreEvent, CoreHandle, Notifier, NotifyLog};

/// 决定配置目录位置的环境变量
const CONFIG_ROOT_VAR: &str = if cfg!(windows) { "APPDATA" } else { "HOME" };

static ENV_LOCK: Mutex<()> = Mutex::new(());
static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 隔离的配置目录：取得环境锁，把配置根环境变量指向临时目录，释放时还原并清理
struct IsolatedConfigDir {
    root: PathBuf,
    previous: Option<OsString>,
    _env_lock: MutexGuard<'static, ()>,
}

impl IsolatedConfigDir {
    fn acquire() -> Self {
        let env_lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!(
            "ble-core-message-dispatch-{}-{}",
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
    fn config_dir(&self) -> PathBuf {
        if cfg!(windows) {
            self.root.join("ble-notification-sync")
        } else {
            self.root.join(".config").join("ble-notification-sync")
        }
    }

    fn config_file(&self) -> PathBuf {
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

struct NoopNotifier;

impl Notifier for NoopNotifier {
    fn send(&self, _log: NotifyLog, _title: &str, _body: &str, _package: Option<&str>) {}
}

struct TestCore {
    env: IsolatedConfigDir,
    core: CoreHandle,
    rx: Receiver<CoreEvent>,
    runtime: tokio::runtime::Runtime,
}

impl TestCore {
    fn new() -> Self {
        let env = IsolatedConfigDir::acquire();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("创建测试运行时失败");
        let core = CoreHandle::new(Arc::new(NoopNotifier), runtime.handle().clone());
        let rx = core.events().subscribe();
        Self {
            env,
            core,
            rx,
            runtime,
        }
    }

    /// 取走订阅以来收到的全部日志行；出现非日志事件即视为失败
    fn take_logs(&mut self) -> Vec<String> {
        let mut logs = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(CoreEvent::Log(message)) => logs.push(message),
                Ok(other) => panic!("期望日志事件，实际 {:?}", other),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(other) => panic!("事件总线状态异常: {:?}", other),
            }
        }
        logs
    }
}

/// 以单个分片（total_seq = 1）投递一条整帧消息，返回核心记录的日志
fn dispatch(t: &mut TestCore, msg_type: u8, payload: &[u8]) -> Vec<String> {
    let core = t.core.clone();
    t.runtime.block_on(ble::handle_full_message(&core, msg_type, payload));
    t.take_logs()
}

#[test]
fn malformed_register_leaves_no_device_and_no_config() {
    let mut t = TestCore::new();

    let logs = dispatch(&mut t, protocol::MSG_REGISTER, br#"{"app_name":"Chat""#);
    assert_eq!(logs.len(), 2, "实际日志: {:?}", logs);
    assert!(logs[1].starts_with("REGISTER 解析失败"), "实际日志: {:?}", logs);

    // JSON 合法但 random 不是 32 字节的 hex
    let logs = dispatch(
        &mut t,
        protocol::MSG_REGISTER,
        br#"{"app_name":"Chat","package":"com.example.chat","random":"abcd"}"#,
    );
    assert_eq!(logs[1], "REGISTER: random 格式错误");

    assert!(t.core.paired_devices().unwrap().is_empty());
    assert!(
        !t.env.config_file().exists(),
        "非法注册帧不应登记设备，也不应落盘"
    );
}

#[test]
fn notify_for_unpaired_package_stops_before_keyring() {
    let mut t = TestCore::new();

    // 载荷连包名长度、Nonce 与密文都放不下
    let logs = dispatch(&mut t, protocol::MSG_NOTIFY, &[0x05, 0x01, 0x02, 0x03, 0x04]);
    assert_eq!(logs.last().unwrap(), "通知 Payload 过短: 5");

    // 结构合法，但包名没有对应的已绑定设备：不应去读任何密钥
    let package = b"com.example.none";
    let mut payload = vec![package.len() as u8];
    payload.extend_from_slice(package);
    payload.extend_from_slice(&[0u8; 13]);
    let logs = dispatch(&mut t, protocol::MSG_NOTIFY, &payload);
    assert_eq!(
        logs.last().unwrap(),
        "未找到包名为 com.example.none 的已绑定设备"
    );
}

#[test]
fn frame_types_route_to_their_handlers() {
    let mut t = TestCore::new();

    let logs = dispatch(&mut t, protocol::MSG_ICON_END, &[]);
    assert_eq!(logs.last().unwrap(), "BLE 收到图标传输完成帧 (0x05)");

    // 没有设备注册过时收到图标数据：只记录，不写图标文件
    let logs = dispatch(&mut t, protocol::MSG_ICON_DATA, &[0x89, 0x50]);
    assert_eq!(logs.last().unwrap(), "收到 App 图标数据，但未找到匹配包名");
    assert!(!t.env.config_dir().join("icons").exists());

    // 未定义的帧类型只记录收到，不进入任何处理函数
    let logs = dispatch(&mut t, 0x7F, &[0x01]);
    assert_eq!(logs, ["收到消息: 类型=7F, 长度=1"]);
}
