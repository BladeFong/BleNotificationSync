/// 托盘菜单文案
pub struct TrayMenuText {
    pub show: &'static str,
    /// 打开 Web 控制台：Web 版托盘首项，由托盘宿主在本地调起浏览器
    pub open_console: &'static str,
    pub start_service: &'static str,
    pub autostart: &'static str,
    pub silent: &'static str,
    pub quit: &'static str,
}

/// 检测系统语言是否为中文
pub fn is_chinese_locale() -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        if let Ok(output) = std::process::Command::new("powershell")
            .args(&["-Command", "(Get-Culture).TwoLetterISOLanguageName"])
            .creation_flags(0x08000000)
            .output()
        {
            let lang = String::from_utf8_lossy(&output.stdout).trim().to_lowercase();
            return lang == "zh";
        }
        false
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var("LANG").unwrap_or_default().starts_with("zh")
    }
}

pub fn tray_menu_text() -> TrayMenuText {
    if is_chinese_locale() {
        TrayMenuText {
            show: "显示窗口",
            open_console: "打开控制台",
            start_service: "启动服务",
            autostart: "开机自启动",
            silent: "静默启动服务",
            quit: "退出",
        }
    } else {
        TrayMenuText {
            show: "Show Window",
            open_console: "Open Console",
            start_service: "Start Service",
            autostart: "Auto Start",
            silent: "Silent Start",
            quit: "Quit",
        }
    }
}
