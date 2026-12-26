use crate::events::{CoreEvent, EventBus};

/// 通知流程的过程日志出口：把各版本通知实现中的过程日志写回核心事件总线
#[derive(Clone)]
pub struct NotifyLog(EventBus);

impl NotifyLog {
    /// 为事件总线构造日志出口：`Core::send_notification` 之外的调用方（如各版本外壳核对
    /// 自己通知实现写回的过程日志）据此拿到通往同一条总线的出口
    pub fn new(bus: EventBus) -> Self {
        Self(bus)
    }

    pub fn log(&self, message: impl Into<String>) {
        self.0.emit(CoreEvent::Log(message.into()));
    }
}

/// 系统通知出口：具体呈现方式（WinRT Toast、托盘气泡等）由各版本外壳实现并注入
pub trait Notifier: Send + Sync {
    /// 发送一条系统通知；`log` 用于记录通知流程中的过程日志
    fn send(&self, log: NotifyLog, title: &str, body: &str, package: Option<&str>);
}
