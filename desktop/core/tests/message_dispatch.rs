//! 整帧消息进入核心后的分派：按帧类型路由到各处理函数，非法载荷在产生副作用前被拦下。
//!
//! 注册成功与通知解密两条路径都要读系统凭据库，这里只覆盖它们之前的校验分支。

mod common;

use ble_notification_core::{ble, protocol};
use common::TestCore;

/// 以单个分片（total_seq = 1）投递一条整帧消息，返回核心记录的日志
fn dispatch(t: &mut TestCore, msg_type: u8, payload: &[u8]) -> Vec<String> {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(ble::handle_full_message(&t.core, msg_type, payload));
    t.take_logs()
}

#[test]
fn malformed_register_leaves_no_device_and_no_config() {
    let mut t = TestCore::new(None);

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
    let mut t = TestCore::new(None);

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
    let mut t = TestCore::new(None);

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
