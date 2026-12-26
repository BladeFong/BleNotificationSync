use std::str::FromStr;

/// 托盘菜单项：配置生成与宿主事件共用同一份标识，取值与 Tauri 版的菜单 id 一致。
/// “打开控制台”是 URL 项，由宿主在本地调起浏览器、不上报点击，因此不在其中。
/// 声明顺序即菜单里的先后顺序
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TrayMenuId {
    /// 启动服务（复选项）
    BleService,
    /// 开机自启动（复选项）
    Autostart,
    /// 静默启动服务（复选项）
    Silent,
    /// 退出（普通动作项）
    Quit,
}

/// 全部菜单项，顺序与托盘菜单中带标识各项的顺序一致
pub const ALL_MENU_IDS: [TrayMenuId; 4] = [
    TrayMenuId::BleService,
    TrayMenuId::Autostart,
    TrayMenuId::Silent,
    TrayMenuId::Quit,
];

impl TrayMenuId {
    /// 宿主协议中该项的标识
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BleService => "ble_service",
            Self::Autostart => "autostart",
            Self::Silent => "silent",
            Self::Quit => "quit",
        }
    }

    /// 是否为复选项：只有复选项带勾选态，可以被回写
    pub fn is_checkable(self) -> bool {
        self != Self::Quit
    }
}

/// 解析失败只说明标识不在 `ALL_MENU_IDS` 之内，原始字符串由调用方自行持有
impl FromStr for TrayMenuId {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ALL_MENU_IDS
            .into_iter()
            .find(|id| id.as_str() == s)
            .ok_or(())
    }
}
