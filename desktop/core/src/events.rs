use tokio::sync::broadcast;

/// 核心对外汇报的事件
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreEvent {
    /// 日志行
    Log(String),
    /// BLE 服务运行状态变化
    BleStatus(bool),
    /// 新设备绑定完成，载荷为设备信息 JSON 字符串
    DeviceRegistered(String),
}

/// 广播式事件总线：发布不阻塞，没有订阅者时事件直接丢弃
#[derive(Clone)]
pub struct EventBus {
    tx: broadcast::Sender<CoreEvent>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity);
        Self { tx }
    }

    pub fn emit(&self, event: CoreEvent) {
        let _ = self.tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CoreEvent> {
        self.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_emit_without_subscribers_is_dropped() {
        let bus = EventBus::new(4);
        bus.emit(CoreEvent::Log("无人订阅".to_string()));
        // 订阅晚于发布的事件不应补发
        assert!(matches!(
            bus.subscribe().try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn test_subscribers_receive_events_in_order() {
        let bus = EventBus::new(4);
        let mut rx = bus.subscribe();
        bus.emit(CoreEvent::BleStatus(true));
        bus.emit(CoreEvent::Log("已启动".to_string()));

        assert_eq!(rx.try_recv().unwrap(), CoreEvent::BleStatus(true));
        assert_eq!(rx.try_recv().unwrap(), CoreEvent::Log("已启动".to_string()));
    }

    #[test]
    fn test_slow_subscriber_gets_lagged_then_resumes_from_oldest_retained() {
        let bus = EventBus::new(2);
        let mut rx = bus.subscribe();
        for i in 0..5 {
            bus.emit(CoreEvent::Log(i.to_string()));
        }

        // 外壳收到 Lagged 后按核心当前状态补一次同步，随后必须还能继续收事件
        assert!(matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Lagged(3))));
        assert_eq!(rx.try_recv().unwrap(), CoreEvent::Log("3".to_string()));
        assert_eq!(rx.try_recv().unwrap(), CoreEvent::Log("4".to_string()));
    }

    #[test]
    fn test_subscribe_again_after_all_subscribers_dropped() {
        let bus = EventBus::new(4);
        let rx = bus.subscribe();
        bus.emit(CoreEvent::Log("退订前".to_string()));
        drop(rx);

        bus.emit(CoreEvent::Log("无人订阅期间".to_string()));
        let mut rx = bus.subscribe();
        bus.emit(CoreEvent::BleStatus(true));

        assert_eq!(rx.try_recv().unwrap(), CoreEvent::BleStatus(true));
    }
}
