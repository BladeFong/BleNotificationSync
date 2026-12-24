use std::sync::atomic::{AtomicU64, Ordering};
use tauri::{AppHandle, Emitter, Manager};

/// 通知清理状态：epoch 防抖，3 分钟内收到新通知则顺延
pub struct NotifyState {
    pub cleanup_epoch: AtomicU64,
}

impl Default for NotifyState {
    fn default() -> Self {
        Self { cleanup_epoch: AtomicU64::new(0) }
    }
}

/// 弹出系统通知（平台分流入口）
pub fn send(app_handle: &AppHandle, title: &str, body: &str, package: Option<&str>) {
    let app_handle = app_handle.clone();
    let title = title.to_string();
    let body = body.to_string();
    let package = package.map(|s| s.to_string());

    tokio::spawn(async move {
        send_inner(&app_handle, &title, &body, package.as_deref()).await;
    });
}

#[cfg(target_os = "windows")]
async fn send_inner(app_handle: &AppHandle, title: &str, body: &str, package: Option<&str>) {
    if is_installed(app_handle) {
        match send_notify_winrt(app_handle, title, body, package) {
            Ok(()) => {
                let _ = app_handle.emit("log-message", format!("通知已发送: {} - {}", title, body));
                return;
            }
            Err(e) => {
                let _ = app_handle.emit("log-message", format!("原生通知失败: {}", e));
            }
        }
    }
    // 托盘气球通知（复用已有托盘图标并展示自定义图标）
    match send_tray_balloon(app_handle, title, body, package) {
        Ok(()) => {
            let _ = app_handle.emit("log-message", format!("通知已发送: {} - {}", title, body));
            return;
        }
        Err(e) => {
            let _ = app_handle.emit("log-message", format!("托盘通知失败: {}", e));
        }
    }
    // PowerShell 通知兜底（开发版或原生通知失败时）
    send_powershell(app_handle, title, body);
}

#[cfg(not(target_os = "windows"))]
async fn send_inner(app_handle: &AppHandle, title: &str, body: &str, package: Option<&str>) {
    match send_notify_nix(title, body, package) {
        Ok(()) => {
            let _ = app_handle.emit("log-message", format!("通知已发送: {} - {}", title, body));
        }
        Err(e) => {
            let _ = app_handle.emit("log-message", format!("通知发送失败: {}", e));
        }
    }
}

// ── Windows: WinRT Toast ──

#[cfg(target_os = "windows")]
fn send_notify_winrt(
    app_handle: &AppHandle,
    title: &str,
    body: &str,
    package: Option<&str>,
) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use winrt_notification::{Toast, IconCrop, Duration};

    const NO_WINDOW: u32 = 0x08000000;

    let app_id = app_handle.config().identifier.clone();
    let mut toast = Toast::new(&app_id)
        .title(title)
        .text1(body)
        .duration(Duration::Short);

    let mut icon_set = false;
    if let Some(pkg) = package {
        if let Some(app_icon_path) = crate::config::get_app_icon_path(pkg) {
            if app_icon_path.exists() {
                let _ = app_handle.emit("log-message", format!(
                    "[通知图标] WinRT Toast 使用图标: {}",
                    app_icon_path.to_string_lossy()
                ));
                toast = toast.icon(&app_icon_path, IconCrop::Square, "App Icon");
                icon_set = true;
            }
        }
    }

    if !icon_set {
        if let Ok(exe) = tauri::utils::platform::current_exe() {
            if let Some(dir) = exe.parent() {
                let icon_path = dir.join("icon.ico");
                if icon_path.exists() {
                    toast = toast.icon(&icon_path, IconCrop::Square, "App Icon");
                }
            }
        }
    }

    toast.show().map_err(|e| format!("WinRT Toast 展现失败: {:?}", e))?;

    // Toast 展示后 3 分钟清理操作中心残留；期间有新通知则 epoch 递增，旧任务自动放弃
    let my_epoch = app_handle
        .state::<NotifyState>()
        .cleanup_epoch
        .fetch_add(1, Ordering::SeqCst)
        + 1;
    let app_handle_owned = app_handle.clone();
    let app_id_cleanup = app_id.clone();

    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(180)).await;
        if app_handle_owned
            .state::<NotifyState>()
            .cleanup_epoch
            .load(Ordering::SeqCst)
            != my_epoch
        {
            return; // 后续通知已更新 epoch，由新任务负责清理
        }
        let ps_script = format!(
            "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null; [Windows.UI.Notifications.ToastNotificationManager]::History.Clear('{}')",
            app_id_cleanup
        );
        let _ = std::process::Command::new("powershell")
            .args(&["-NoProfile", "-Command", &ps_script])
            .creation_flags(NO_WINDOW)
            .output();
    });

    Ok(())
}

// ── Windows: 托盘气球通知 ──

/// 托盘图标 uID 探测上限：tray-icon 的 uID 从 1 递增，逐个探测避免硬编码
#[cfg(target_os = "windows")]
const MAX_TRAY_UID: u32 = 64;

/// HICON 缓存键：图标路径 + 文件元数据，同路径图标被重新配对覆盖时生成新句柄
#[cfg(target_os = "windows")]
#[derive(Hash, PartialEq, Eq)]
struct IconCacheKey {
    path: std::path::PathBuf,
    len: u64,
    modified_millis: u128,
}

/// 缓存的 HICON 原始句柄值：生成后随进程常驻，进程退出由系统回收
#[cfg(target_os = "windows")]
struct CachedHicon(isize);

/// 进程级 HICON 缓存：同一来源的通知复用同一句柄，避免通知风暴下重复创建与累积
#[cfg(target_os = "windows")]
fn icon_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<IconCacheKey, CachedHicon>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<IconCacheKey, CachedHicon>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(target_os = "windows")]
fn build_icon_cache_key(path: &std::path::Path) -> IconCacheKey {
    let metadata = std::fs::metadata(path).ok();
    let len = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
    let modified_millis = metadata
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis())
        .unwrap_or(0);
    IconCacheKey {
        path: path.to_path_buf(),
        len,
        modified_millis,
    }
}

#[cfg(target_os = "windows")]
fn load_cached_hicon(
    path: &std::path::Path,
    loader: impl FnOnce(
        &std::path::Path,
    ) -> Result<windows::Win32::UI::WindowsAndMessaging::HICON, String>,
) -> Result<windows::Win32::UI::WindowsAndMessaging::HICON, String> {
    use windows::Win32::UI::WindowsAndMessaging::HICON;

    let key = build_icon_cache_key(path);
    let mut cache = icon_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = cache.get(&key) {
        // SAFETY: 缓存中的句柄为进程生命周期内保持有效的自有 HICON。
        return Ok(HICON(cached.0 as *mut core::ffi::c_void));
    }
    let hicon = loader(path)?;
    cache.insert(key, CachedHicon(hicon.0 as isize));
    Ok(hicon)
}

/// 收集当前进程的所有顶层窗口（含托盘图标注册的隐藏消息窗口）
#[cfg(target_os = "windows")]
// SAFETY: 仅作为 EnumWindows 的回调传入；find_tray_icon 保证 lparam 指向本次调用期间存活的
// Vec<HWND>，hwnd 为系统传入的有效窗口句柄，回调同步完成后不再访问该指针。
unsafe extern "system" fn collect_process_windows(
    hwnd: windows::Win32::Foundation::HWND,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::core::BOOL {
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

    // SAFETY: lparam 由 find_tray_icon 经 EnumWindows 传入，指向调用期间存活的 Vec<HWND>，
    // 回调同步执行且期间无其他可变引用。
    let hwnds = &mut *(lparam.0 as *mut Vec<windows::Win32::Foundation::HWND>);
    let mut pid = 0u32;
    // SAFETY: hwnd 为 EnumWindows 提供的有效窗口句柄，pid 为栈上有效输出指针。
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == std::process::id() {
        hwnds.push(hwnd);
    }
    windows::core::BOOL(1)
}

/// 定位当前进程已注册的托盘图标 `(HWND, uID)`
#[cfg(target_os = "windows")]
fn find_tray_icon() -> Result<(windows::Win32::Foundation::HWND, u32), String> {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::Shell::{Shell_NotifyIconGetRect, NOTIFYICONIDENTIFIER};
    use windows::Win32::UI::WindowsAndMessaging::EnumWindows;

    let mut hwnds: Vec<HWND> = Vec::new();
    let lparam = LPARAM((&mut hwnds as *mut Vec<HWND>) as isize);
    // SAFETY: collect_process_windows 与回调签名匹配；lparam 指向本函数栈上的 hwnds，
    // EnumWindows 同步调用回调并在返回前完成所有写入。
    if let Err(e) = unsafe { EnumWindows(Some(collect_process_windows), lparam) } {
        if hwnds.is_empty() {
            return Err(format!("EnumWindows 失败: {}", e));
        }
    }

    for hwnd in hwnds {
        for uid in 0..=MAX_TRAY_UID {
            let identifier = NOTIFYICONIDENTIFIER {
                cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
                hWnd: hwnd,
                uID: uid,
                guidItem: windows::core::GUID::zeroed(),
            };
            // SAFETY: identifier 位于栈上且 cbSize 已按结构体大小初始化，FFI 仅同步读取该结构。
            if unsafe { Shell_NotifyIconGetRect(&identifier) }.is_ok() {
                return Ok((hwnd, uid));
            }
        }
    }

    Err("未找到当前进程注册的托盘图标".to_string())
}

/// 用 CreateIconFromResourceEx 直接解析 PNG 并生成 256×256 HICON（自有句柄）
#[cfg(target_os = "windows")]
fn load_png_as_hicon(
    path: &std::path::Path,
) -> Result<windows::Win32::UI::WindowsAndMessaging::HICON, String> {
    use windows::Win32::UI::WindowsAndMessaging::{CreateIconFromResourceEx, LR_DEFAULTCOLOR};

    let data = std::fs::read(path).map_err(|e| format!("读取 PNG 失败: {}", e))?;
    if data.is_empty() {
        return Err("PNG 文件为空".to_string());
    }
    // SAFETY: data 在调用期间存活且切片长度与实际数据一致；返回的 HICON 为自有句柄。
    let hicon =
        unsafe { CreateIconFromResourceEx(&data, true, 0x0003_0000, 256, 256, LR_DEFAULTCOLOR) }
            .map_err(|e| format!("CreateIconFromResourceEx 解析 PNG 失败: {}", e))?;
    Ok(hicon)
}

/// 从程序目录 icon.ico 加载 256×256 HICON（自有句柄）
#[cfg(target_os = "windows")]
fn load_ico_hicon(
    path: &std::path::Path,
) -> Result<windows::Win32::UI::WindowsAndMessaging::HICON, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{LoadImageW, HICON, IMAGE_ICON, LR_LOADFROMFILE};

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: wide 为 NUL 结尾的 UTF-16 路径且在调用期间存活；返回的 HICON 为自有句柄。
    let handle = unsafe {
        LoadImageW(
            None,
            PCWSTR(wide.as_ptr()),
            IMAGE_ICON,
            256,
            256,
            LR_LOADFROMFILE,
        )
    }
    .map_err(|e| format!("LoadImageW 失败: {}", e))?;
    Ok(HICON(handle.0))
}

/// 按优先级选择气球通知图标：package 缓存 PNG → 程序目录 icon.ico → 系统信息图标
#[cfg(target_os = "windows")]
fn select_balloon_icon(
    app_handle: &AppHandle,
    package: Option<&str>,
) -> Result<windows::Win32::UI::WindowsAndMessaging::HICON, String> {
    use windows::Win32::UI::WindowsAndMessaging::{LoadIconW, IDI_INFORMATION};

    // 1. package 对应的缓存 PNG
    match package {
        Some(pkg) => match crate::config::get_app_icon_path(pkg) {
            Some(path) => match load_cached_hicon(&path, load_png_as_hicon) {
                Ok(hicon) => {
                    let _ = app_handle.emit(
                        "log-message",
                        format!("[通知图标] 使用 package 缓存图标: {}", path.to_string_lossy()),
                    );
                    return Ok(hicon);
                }
                Err(e) => {
                    let _ = app_handle.emit(
                        "log-message",
                        format!(
                            "[通知图标] 加载 package 缓存图标失败 ({}): {}",
                            path.to_string_lossy(),
                            e
                        ),
                    );
                }
            },
            None => {
                let _ = app_handle.emit(
                    "log-message",
                    format!("[通知图标] 未找到 package 缓存图标: {}", pkg),
                );
            }
        },
        None => {
            let _ = app_handle.emit("log-message", "[通知图标] 通知未携带 package，跳过缓存图标");
        }
    }

    // 2. 程序目录 icon.ico
    match tauri::utils::platform::current_exe() {
        Ok(exe) => match exe.parent().map(|dir| dir.join("icon.ico")) {
            Some(path) if path.exists() => match load_cached_hicon(&path, load_ico_hicon) {
                Ok(hicon) => {
                    let _ = app_handle.emit(
                        "log-message",
                        format!("[通知图标] 使用程序目录图标: {}", path.to_string_lossy()),
                    );
                    return Ok(hicon);
                }
                Err(e) => {
                    let _ = app_handle.emit(
                        "log-message",
                        format!(
                            "[通知图标] 加载程序目录图标失败 ({}): {}",
                            path.to_string_lossy(),
                            e
                        ),
                    );
                }
            },
            _ => {
                let _ = app_handle.emit(
                    "log-message",
                    "[通知图标] 程序目录未找到 icon.ico，尝试系统图标兜底",
                );
            }
        },
        Err(e) => {
            let _ = app_handle.emit(
                "log-message",
                format!("[通知图标] 获取程序路径失败，跳过 icon.ico: {}", e),
            );
        }
    }

    // 3. 系统信息图标兜底（共享句柄，不缓存、不销毁）
    // SAFETY: IDI_INFORMATION 为系统预定义图标资源，参数合法；返回的句柄为系统共享，不销毁。
    match unsafe { LoadIconW(None, IDI_INFORMATION) } {
        Ok(hicon) => {
            let _ = app_handle.emit(
                "log-message",
                "[通知图标] 使用系统信息图标兜底（共享句柄，不销毁）",
            );
            Ok(hicon)
        }
        Err(e) => {
            let msg = format!("LoadIconW(IDI_INFORMATION) 失败: {}", e);
            let _ = app_handle.emit("log-message", format!("[通知图标] {}", msg));
            Err(msg)
        }
    }
}

/// 将字符串写入定长 UTF-16 缓冲区：预留末尾 NUL，超长时按完整字符截断
#[cfg(target_os = "windows")]
fn write_utf16_truncated(text: &str, buffer: &mut [u16]) {
    buffer.fill(0);
    let Some(max_units) = buffer.len().checked_sub(1) else {
        return;
    };
    let mut written = 0usize;
    for ch in text.chars() {
        let mut units = [0u16; 2];
        let encoded = ch.encode_utf16(&mut units);
        if written + encoded.len() > max_units {
            break;
        }
        buffer[written..written + encoded.len()].copy_from_slice(encoded);
        written += encoded.len();
    }
}

/// 通过现有 Tauri 托盘图标发送气球通知，并展示自定义大图标
#[cfg(target_os = "windows")]
fn send_tray_balloon(
    app_handle: &AppHandle,
    title: &str,
    body: &str,
    package: Option<&str>,
) -> Result<(), String> {
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_INFO, NIIF_LARGE_ICON, NIIF_USER, NIM_MODIFY, NOTIFYICONDATAW,
        NOTIFYICONDATAW_0,
    };

    let (hwnd, uid) = find_tray_icon().map_err(|e| {
        let _ =
            app_handle.emit("log-message", format!("[托盘通知] 定位托盘图标失败: {}", e));
        e
    })?;

    let hicon = select_balloon_icon(app_handle, package).map_err(|e| {
        let _ = app_handle.emit("log-message", format!("[托盘通知] 通知图标不可用: {}", e));
        e
    })?;

    let mut title_buf = [0u16; 64];
    let mut info_buf = [0u16; 256];
    write_utf16_truncated(title, &mut title_buf);
    write_utf16_truncated(body, &mut info_buf);

    let data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: uid,
        uFlags: NIF_INFO,
        szInfo: info_buf,
        szInfoTitle: title_buf,
        Anonymous: NOTIFYICONDATAW_0 { uTimeout: 5000 },
        dwInfoFlags: NIIF_USER | NIIF_LARGE_ICON,
        hBalloonIcon: hicon,
        ..Default::default()
    };

    // SAFETY: data 在栈上完整初始化且 cbSize 正确，hWnd/uID 来自 find_tray_icon，字符串均以 NUL 结尾，
    // hBalloonIcon 由进程级缓存或系统共享句柄提供，展示期间保持有效；FFI 仅同步读取该结构。
    let sent = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    if sent.as_bool() {
        let _ = app_handle.emit(
            "log-message",
            format!("[托盘通知] 已通过托盘图标发送通知 (uID={}): {}", uid, title),
        );
        Ok(())
    } else {
        let err = windows::core::Error::from_win32();
        let msg = format!("Shell_NotifyIconW(NIM_MODIFY) 失败: {}", err);
        let _ = app_handle.emit("log-message", format!("[托盘通知] {}", msg));
        Err(msg)
    }
}

// ── 非 Windows: notify-rust ──

#[cfg(not(target_os = "windows"))]
fn send_notify_nix(title: &str, body: &str, package: Option<&str>) -> Result<(), String> {
    let mut notification = notify_rust::Notification::new();
    notification.summary(title);
    notification.body(body);

    if let Some(pkg) = package {
        if let Some(app_icon_path) = crate::config::get_app_icon_path(pkg) {
            notification.icon(&app_icon_path.to_string_lossy());
        }
    }

    notification
        .show()
        .map(|_| ())
        .map_err(|e| format!("notify-rust 发送失败: {:?}", e))
}

// ── Windows: 安装版检测 ──

#[cfg(target_os = "windows")]
fn is_installed(app_handle: &AppHandle) -> bool {
    use std::os::windows::process::CommandExt;
    const NO_WINDOW: u32 = 0x08000000;

    let exe_path = match tauri::utils::platform::current_exe() {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(e) => {
            let _ = app_handle.emit("log-message", format!("[通知检测] 获取运行路径失败: {}", e));
            return false;
        }
    };

    let output = match std::process::Command::new("reg")
        .args(&[
            "query",
            r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\BLE Notification Sync",
            "/v",
            "InstallLocation",
        ])
        .creation_flags(NO_WINDOW)
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            let _ = app_handle.emit("log-message", format!("[通知检测] 注册表查询失败: {}", e));
            return false;
        }
    };

    if !output.status.success() {
        let _ = app_handle.emit("log-message", "[通知检测] 注册表查询无结果，使用 PowerShell 通知");
        return false;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let install_path = stdout
        .lines()
        .find(|l| l.contains("InstallLocation"))
        .and_then(|l| l.split("REG_SZ").nth(1))
        .map(|s| s.trim().trim_matches('"').trim())
        .unwrap_or("");

    if install_path.is_empty() {
        let _ = app_handle.emit("log-message", "[通知检测] 注册表中 InstallLocation 为空，使用 PowerShell 通知");
        return false;
    }

    let exe_lower = exe_path.to_lowercase().replace("\\\\?\\", "");
    let install_lower = install_path.to_lowercase();
    let matched = exe_lower.contains(&install_lower);

    let _ = app_handle.emit("log-message", format!("[通知检测] 运行路径: {}", exe_lower));
    let _ = app_handle.emit("log-message", format!("[通知检测] 安装路径: {}", install_lower));
    let _ = app_handle.emit("log-message", format!("[通知检测] 路径匹配: {}", matched));

    matched
}

// ── Windows: PowerShell BalloonTip 兜底 ──

#[cfg(target_os = "windows")]
fn send_powershell(app_handle: &AppHandle, title: &str, body: &str) {
    use std::os::windows::process::CommandExt;
    const NO_WINDOW: u32 = 0x08000000;

    let safe_title = title.replace('\'', "''");
    let safe_body = body.replace('\'', "''");

    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $n = New-Object System.Windows.Forms.NotifyIcon; \
         $n.Icon = [System.Drawing.SystemIcons]::Information; \
         $n.Visible = $true; \
         $n.ShowBalloonTip(5000, '{}', '{}', [System.Windows.Forms.ToolTipIcon]::Info); \
         Start-Sleep -Seconds 2",
        safe_title, safe_body
    );

    match std::process::Command::new("powershell")
        .args(&["-NoProfile", "-Command", &script])
        .creation_flags(NO_WINDOW)
        .output()
    {
        Ok(output) => {
            if output.status.success() {
                let _ = app_handle.emit("log-message", "PowerShell 通知已发送".to_string());
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let _ = app_handle.emit("log-message", format!("PowerShell 通知失败: {}", stderr));
            }
        }
        Err(e) => {
            let _ = app_handle.emit("log-message", format!("PowerShell 启动失败: {}", e));
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    /// 32×32 透明底蓝色圆形 PNG 夹具，覆盖 CreateIconFromResourceEx 解析 PNG 路径
    const TEST_PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 32, 0, 0, 0, 32, 8,
        6, 0, 0, 0, 115, 122, 122, 244, 0, 0, 0, 101, 73, 68, 65, 84, 120, 218, 237, 215, 203, 13,
        0, 32, 8, 68, 65, 202, 177, 88, 123, 198, 10, 252, 32, 32, 27, 179, 36, 158, 223, 156, 20,
        69, 56, 198, 105, 93, 117, 117, 202, 194, 105, 16, 107, 56, 20, 226, 141, 187, 16, 81, 241,
        43, 68, 116, 220, 132, 200, 138, 31, 35, 74, 1, 217, 241, 45, 162, 20, 240, 42, 62, 69, 16,
        64, 0, 1, 229, 0, 222, 132, 124, 13, 97, 22, 18, 136, 149, 12, 98, 41, 133, 88, 203, 33,
        62, 38, 48, 95, 179, 111, 103, 0, 211, 7, 124, 171, 186, 204, 118, 131, 0, 0, 0, 0, 73,
        69, 78, 68, 174, 66, 96, 130,
    ];

    /// 程序自带图标，覆盖 LoadImageW(LR_LOADFROMFILE) 路径
    const TEST_ICO: &[u8] = include_bytes!("../icons/icon.ico");

    /// 串行执行 PNG 图标用例
    static PNG_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "ble-notify-test-{}-{}",
                std::process::id(),
                name
            ));
            let _ = std::fs::remove_file(&path);
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn nul_terminated_prefix(buffer: &[u16]) -> &[u16] {
        assert!(!buffer.is_empty());
        assert_eq!(*buffer.last().unwrap(), 0, "缓冲区末尾必须为 NUL");
        let nul_index = buffer.iter().position(|&unit| unit == 0).unwrap();
        &buffer[..nul_index]
    }

    #[test]
    fn test_write_utf16_empty_text_zeroes_prefilled_buffer() {
        let mut buffer = [0xFFFFu16; 16];
        write_utf16_truncated("", &mut buffer);
        assert_eq!(buffer, [0u16; 16]);
    }

    #[test]
    fn test_write_utf16_zero_length_buffer_does_not_panic() {
        write_utf16_truncated("abc", &mut []);
    }

    #[test]
    fn test_write_utf16_single_unit_buffer_only_holds_nul() {
        let mut buffer = [0xFFFFu16; 1];
        write_utf16_truncated("abc", &mut buffer);
        assert_eq!(buffer, [0u16]);
    }

    #[test]
    fn test_write_utf16_short_text_clears_tail() {
        let mut buffer = [0xFFFFu16; 8];
        write_utf16_truncated("hi", &mut buffer);
        assert_eq!(
            buffer,
            [b'h' as u16, b'i' as u16, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn test_write_utf16_fits_exact_title_capacity() {
        let mut buffer = [0u16; 64];
        let title = "标".repeat(63);
        write_utf16_truncated(&title, &mut buffer);
        let expected: Vec<u16> = title.encode_utf16().collect();
        assert_eq!(&buffer[..63], expected.as_slice());
        assert_eq!(buffer[63], 0);
    }

    #[test]
    fn test_write_utf16_fits_exact_info_capacity() {
        let mut buffer = [0u16; 256];
        let body = "n".repeat(255);
        write_utf16_truncated(&body, &mut buffer);
        let expected: Vec<u16> = body.encode_utf16().collect();
        assert_eq!(&buffer[..255], expected.as_slice());
        assert_eq!(buffer[255], 0);
    }

    #[test]
    fn test_write_utf16_truncates_overlong_text_and_zeroes_tail() {
        let mut buffer = [0xFFFFu16; 64];
        let title = "abcdefghij".repeat(10);
        write_utf16_truncated(&title, &mut buffer);
        let expected: Vec<u16> = title.encode_utf16().take(63).collect();
        assert_eq!(&buffer[..63], expected.as_slice());
        assert_eq!(buffer[63], 0);
    }

    #[test]
    fn test_write_utf16_does_not_split_surrogate_pair() {
        // 缓冲区 64 最多写 63 单元；31 个 emoji 占 62 单元，第 32 个必须整体丢弃
        let mut buffer = [0xFFFFu16; 64];
        let title = "😀".repeat(32);
        write_utf16_truncated(&title, &mut buffer);
        let prefix = nul_terminated_prefix(&buffer);
        assert_eq!(prefix.len(), 62);
        assert_eq!(String::from_utf16(prefix).unwrap(), "😀".repeat(31));
        assert_eq!(buffer[62], 0);
        assert_eq!(buffer[63], 0);
    }

    #[test]
    fn test_write_utf16_drops_surrogate_pair_when_only_one_unit_left() {
        let mut buffer = [0xFFFFu16; 3];
        write_utf16_truncated("a😀", &mut buffer);
        assert_eq!(buffer, [b'a' as u16, 0, 0]);
    }

    #[test]
    fn test_write_utf16_output_is_always_valid_prefix() {
        let long_emoji = "😀".repeat(40);
        let samples: [&str; 6] = [
            "",
            "a",
            "中文通知",
            "abc😀def",
            "🎉混合abc😀尾巴",
            long_emoji.as_str(),
        ];
        for text in samples {
            let max_units = text.encode_utf16().count();
            for len in 0..=max_units + 2 {
                let mut buffer = vec![0xFFFFu16; len];
                write_utf16_truncated(text, &mut buffer);
                if len == 0 {
                    continue;
                }
                let prefix = nul_terminated_prefix(&buffer);
                let written = String::from_utf16(prefix)
                    .expect("截断结果必须是合法 UTF-16，不能留下半个代理对");
                assert!(
                    text.starts_with(&written),
                    "text={text:?} len={len} 截断结果不是原文前缀: {written:?}"
                );
                assert!(
                    buffer[prefix.len()..].iter().all(|&unit| unit == 0),
                    "text={text:?} len={len} 截断后的尾区必须清零"
                );
            }
        }
    }

    #[test]
    fn test_find_tray_icon_returns_err_when_no_tray_registered() {
        // 单元测试进程未注册托盘图标，定位失败是上层回退 PowerShell 的前提
        assert!(find_tray_icon().is_err());
    }

    #[test]
    fn test_load_png_as_hicon_creates_valid_icon() {
        let _guard = PNG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file = TempFile::new("valid.png");
        std::fs::write(file.path(), TEST_PNG).unwrap();

        let hicon = load_png_as_hicon(file.path())
            .expect("CreateIconFromResourceEx 应能将有效 PNG 转为 HICON");
        assert!(!hicon.is_invalid());
        // SAFETY: hicon 由 load_png_as_hicon 创建且为自有句柄，尚未销毁。
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::DestroyIcon(hicon)
                .expect("自有 HICON 应可销毁");
        }
    }

    #[test]
    fn test_load_png_as_hicon_returns_err_for_missing_file() {
        let _guard = PNG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file = TempFile::new("missing.png");

        assert!(load_png_as_hicon(file.path()).is_err());
    }

    #[test]
    fn test_load_png_as_hicon_returns_err_for_invalid_png() {
        let _guard = PNG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file = TempFile::new("invalid.png");
        std::fs::write(file.path(), b"not a png").unwrap();

        assert!(load_png_as_hicon(file.path()).is_err());
    }

    #[test]
    fn test_load_cached_hicon_reuses_same_source_without_new_handle() {
        let _guard = PNG_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file = TempFile::new("cache-reuse.png");
        std::fs::write(file.path(), TEST_PNG).unwrap();

        let first = load_cached_hicon(file.path(), load_png_as_hicon)
            .expect("首次加载 PNG 应成功并写入缓存");
        let second = load_cached_hicon(file.path(), load_png_as_hicon)
            .expect("相同来源应命中缓存");
        assert_eq!(first.0, second.0, "相同来源应复用同一 HICON 句柄");
    }

    #[test]
    fn test_load_ico_hicon_creates_valid_icon_and_rejects_missing_file() {
        let file = TempFile::new("valid.ico");
        std::fs::write(file.path(), TEST_ICO).unwrap();

        let hicon = load_ico_hicon(file.path()).expect("LoadImageW 应能加载有效 ico");
        assert!(!hicon.is_invalid());
        // SAFETY: hicon 由 load_ico_hicon 创建且为自有句柄，尚未销毁。
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::DestroyIcon(hicon)
                .expect("自有 HICON 应可销毁");
        }

        let missing = TempFile::new("missing.ico");
        assert!(load_ico_hicon(missing.path()).is_err());
    }
}
