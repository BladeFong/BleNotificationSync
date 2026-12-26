pub mod ble;
pub mod config;
pub mod crash_log;
pub mod locale;
pub mod storage;

mod crypto;
mod events;
mod notify;
mod protocol;

#[cfg(test)]
mod message_dispatch_tests;

use std::sync::Arc;
use tokio::runtime::Handle;

pub use events::{CoreEvent, EventBus};
pub use notify::{Notifier, NotifyLog};

/// 事件总线容量：订阅者落后超过该条数会收到 Lagged，日志类事件允许丢弃
const EVENT_BUS_CAPACITY: usize = 256;

/// 桌面接收端共享业务核心：持有 BLE 服务、绑定存储与配置状态，经事件总线对外汇报，
/// 通知经注入的 Notifier 派发；不依赖任何 UI 框架，由各版本外壳驱动
pub struct Core {
    pub(crate) ble: ble::BleState,
    pub(crate) storage: storage::StorageState,
    pub(crate) notifier: Arc<dyn Notifier>,
    pub(crate) runtime: Handle,
    events: EventBus,
}

/// 跨线程共享的核心句柄：需要把核心带入异步任务的入口定义在句柄上
#[derive(Clone)]
pub struct CoreHandle(Arc<Core>);

impl CoreHandle {
    pub fn new(notifier: Arc<dyn Notifier>, runtime: Handle) -> Self {
        Self(Arc::new(Core {
            ble: ble::BleState::default(),
            storage: storage::StorageState::default(),
            notifier,
            runtime,
            events: EventBus::new(EVENT_BUS_CAPACITY),
        }))
    }
}

impl std::ops::Deref for CoreHandle {
    type Target = Core;

    fn deref(&self) -> &Core {
        &self.0
    }
}

impl Core {
    /// 事件总线：外壳订阅后转发到各自的界面或托盘
    pub fn events(&self) -> &EventBus {
        &self.events
    }

    /// 记录一行日志
    pub(crate) fn log(&self, message: impl Into<String>) {
        self.events.emit(CoreEvent::Log(message.into()));
    }

    /// 派发系统通知；package 用于选取对应 App 图标
    pub(crate) fn send_notification(&self, title: &str, body: &str, package: Option<&str>) {
        self.notifier
            .send(NotifyLog::new(self.events.clone()), title, body, package);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 记录调用参数，并像真实通知实现那样经 NotifyLog 写回过程日志
    struct RecordingNotifier(Mutex<Vec<(String, String, Option<String>)>>);

    impl Notifier for RecordingNotifier {
        fn send(&self, log: NotifyLog, title: &str, body: &str, package: Option<&str>) {
            self.0.lock().unwrap().push((
                title.to_string(),
                body.to_string(),
                package.map(str::to_string),
            ));
            log.log(format!("通知已发送: {}", title));
        }
    }

    #[test]
    fn test_send_notification_passes_arguments_to_notifier_and_routes_its_logs() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let notifier = Arc::new(RecordingNotifier(Mutex::new(Vec::new())));
        let core = CoreHandle::new(notifier.clone(), runtime.handle().clone());
        let mut rx = core.events().subscribe();

        core.send_notification("标题", "正文", Some("com.example.app"));
        core.send_notification("无图标通知", "正文", None);

        assert_eq!(
            *notifier.0.lock().unwrap(),
            vec![
                (
                    "标题".to_string(),
                    "正文".to_string(),
                    Some("com.example.app".to_string()),
                ),
                ("无图标通知".to_string(), "正文".to_string(), None),
            ]
        );
        // 通知实现写回的日志必须到达核心的订阅者（外壳再转给前端）
        assert_eq!(
            rx.try_recv().unwrap(),
            CoreEvent::Log("通知已发送: 标题".to_string())
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            CoreEvent::Log("通知已发送: 无图标通知".to_string())
        );
    }
}
