//! 崩溃日志：panic 钩子把崩溃信息写入配置目录下的 crash.log（各平台一致）。
//!
//! 钩子是进程级的，用例结束前必须还原，避免影响同进程的其他用例。

mod common;

use ble_notification_core::crash_log;
use common::IsolatedConfigDir;

#[test]
fn panic_hook_writes_crash_log_into_config_dir() {
    let env = IsolatedConfigDir::acquire();
    let original_hook = std::panic::take_hook();
    crash_log::install_panic_hook();

    let panicked = std::panic::catch_unwind(|| panic!("crash-log 探针"));

    std::panic::set_hook(original_hook);
    assert!(panicked.is_err());

    let content = std::fs::read_to_string(env.config_dir().join("crash.log"))
        .expect("panic 后应在配置目录生成 crash.log");
    assert!(content.starts_with("[FATAL PANIC]"), "实际内容: {}", content);
}
