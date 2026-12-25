/// 安装 panic 钩子：崩溃信息写入配置目录下的 crash.log，便于无控制台窗口的运行方式事后排查
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        eprintln!("[FATAL PANIC] {:?}", info);
        if let Ok(dir) = crate::config::config_dir() {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(dir.join("crash.log"), format!("[FATAL PANIC] {:?}", info));
        }
    }));
}
