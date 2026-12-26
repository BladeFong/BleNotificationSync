//! 托盘宿主需要的静态资源：宿主启动时读取配置文件渲染托盘图标与菜单，
//! 菜单结构在这里一次写定，运行期只能经宿主客户端回写各复选项的勾选态

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ble_notification_core::locale;
use serde::Serialize;

use crate::tray_menu::TrayMenuId;

/// 内嵌的托盘图标（PNG），与可执行文件的图标资源同源；宿主只接受 PNG
const TRAY_ICON: &[u8] = include_bytes!("../icons/icon.png");
/// 图标写入资源目录后的文件名；配置里按它相对配置文件寻址
const ICON_FILE_NAME: &str = "tray-icon.png";
/// 配置文件写入资源目录后的文件名
const CONFIG_FILE_NAME: &str = "tray-config.json";
/// 托盘悬停提示：宿主要求非空，取产品名
const TOOLTIP: &str = "BLE Notification Sync";

/// 三个复选项的初始勾选态：写进配置，宿主启动时据此渲染
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrayMenuChecks {
    /// “启动服务”：BLE 服务当前是否在运行
    pub service_running: bool,
    /// “开机自启动”
    pub autostart: bool,
    /// “静默启动服务”
    pub silent: bool,
}

/// 生成托盘资源失败
#[derive(Debug)]
pub enum TrayConfigError {
    /// 控制台地址不是带主机名的 http/https 绝对地址；宿主遇到这种地址会在启动时报致命错误
    InvalidConsoleUrl(String),
    /// 读写文件失败，operation 说明是哪一步
    Io {
        operation: String,
        source: io::Error,
    },
    /// 序列化配置失败
    Serialize(serde_json::Error),
}

impl fmt::Display for TrayConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConsoleUrl(url) => write!(
                f,
                "控制台地址无效，须为带主机名的 http/https 绝对地址: {}",
                url
            ),
            Self::Io { operation, source } => write!(f, "{}: {}", operation, source),
            Self::Serialize(error) => write!(f, "序列化托盘配置失败: {}", error),
        }
    }
}

impl std::error::Error for TrayConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Serialize(error) => Some(error),
            Self::InvalidConsoleUrl(_) => None,
        }
    }
}

/// 宿主配置文件：字段与 simple-tray-host 的配置契约一一对应
#[derive(Debug, Serialize)]
struct HostConfig {
    /// 托盘图标，相对本配置文件所在目录
    icon: String,
    tooltip: String,
    menu: Vec<HostMenuItem>,
}

/// 宿主菜单项。三类项各自能带的字段由变体限定，拼不出宿主校验拒绝的组合：
/// URL 项不能带 id 与勾选态，勾选态只能出现在带 id 的动作项上
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum HostMenuItem {
    /// URL 项：宿主在本地调起默认浏览器，不上报点击
    Url { text: String, url: String },
    /// 动作项：点击经 click 上报
    Action { id: &'static str, text: String },
    /// 复选项：点击时宿主先在本地翻转勾选，再上报带最新状态的 click
    Check {
        id: &'static str,
        text: String,
        checked: bool,
    },
}

/// 把内嵌的托盘图标与托盘配置写入 `dir`，返回可交给宿主 `--config` 的配置文件路径。
/// 菜单文案按当前系统语言生成；图标内容没有变化时不重写
pub fn write(
    dir: impl AsRef<Path>,
    console_url: &str,
    checks: TrayMenuChecks,
) -> Result<PathBuf, TrayConfigError> {
    validate_console_url(console_url)?;
    let dir = dir.as_ref();
    fs::create_dir_all(dir).map_err(|e| io_error("创建托盘资源目录", e))?;
    write_icon(dir)?;
    let config_path = write_config(dir, console_url, checks)?;
    Ok(config_path)
}

/// 菜单为静态五项，顺序与 Tauri 版一致：打开控制台、启动服务、开机自启动、静默启动、退出
fn build_menu(
    console_url: &str,
    text: &locale::TrayMenuText,
    checks: TrayMenuChecks,
) -> Vec<HostMenuItem> {
    vec![
        HostMenuItem::Url {
            text: text.open_console.to_string(),
            url: console_url.to_string(),
        },
        HostMenuItem::Check {
            id: TrayMenuId::BleService.as_str(),
            text: text.start_service.to_string(),
            checked: checks.service_running,
        },
        HostMenuItem::Check {
            id: TrayMenuId::Autostart.as_str(),
            text: text.autostart.to_string(),
            checked: checks.autostart,
        },
        HostMenuItem::Check {
            id: TrayMenuId::Silent.as_str(),
            text: text.silent.to_string(),
            checked: checks.silent,
        },
        HostMenuItem::Action {
            id: TrayMenuId::Quit.as_str(),
            text: text.quit.to_string(),
        },
    ]
}

/// 宿主要求菜单里的 URL 是带主机名的绝对 http/https 地址；主机部分到首个路径、查询或片段分隔符为止
fn validate_console_url(url: &str) -> Result<(), TrayConfigError> {
    let invalid = || TrayConfigError::InvalidConsoleUrl(url.to_string());
    let lowered = url.to_ascii_lowercase();
    let after_scheme = lowered
        .strip_prefix("https://")
        .or_else(|| lowered.strip_prefix("http://"))
        .ok_or_else(invalid)?;
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.is_empty() {
        Err(invalid())
    } else {
        Ok(())
    }
}

fn write_icon(dir: &Path) -> Result<(), TrayConfigError> {
    let path = dir.join(ICON_FILE_NAME);
    // 每次启动都会经过这里：内容没有变化就不落盘
    if fs::read(&path).is_ok_and(|existing| existing == TRAY_ICON) {
        return Ok(());
    }
    fs::write(&path, TRAY_ICON).map_err(|e| io_error(format!("写入托盘图标 {}", path.display()), e))
}

fn write_config(
    dir: &Path,
    console_url: &str,
    checks: TrayMenuChecks,
) -> Result<PathBuf, TrayConfigError> {
    let config = HostConfig {
        icon: ICON_FILE_NAME.to_string(),
        tooltip: TOOLTIP.to_string(),
        menu: build_menu(console_url, &locale::tray_menu_text(), checks),
    };
    let mut content = serde_json::to_string_pretty(&config).map_err(TrayConfigError::Serialize)?;
    content.push('\n');
    let path = dir.join(CONFIG_FILE_NAME);
    fs::write(&path, content)
        .map_err(|e| io_error(format!("写入托盘配置 {}", path.display()), e))?;
    Ok(path)
}

fn io_error(operation: impl Into<String>, source: io::Error) -> TrayConfigError {
    TrayConfigError::Io {
        operation: operation.into(),
        source,
    }
}
