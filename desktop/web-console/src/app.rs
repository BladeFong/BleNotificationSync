//! Web 控制台版启动流程：单实例、控制台监听与访问令牌、托盘资源与宿主、启动行为、事件循环与退出清理。

use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Write as _};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
#[cfg(target_os = "windows")]
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ble_notification_core::config;
use ble_notification_core::storage;
use ble_notification_core::{CoreEvent, CoreHandle};
use rand::RngCore;
use tokio::net::TcpListener;
use tokio::runtime::Handle;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

use crate::http::ConsoleServer;
use crate::notify::TrayHostNotifier;
use crate::tray_config::{self, TrayMenuChecks};
use crate::tray_host::{TrayHost, TrayHostError, TrayHostEvent, TrayHostLaunch};
use crate::tray_menu::TrayMenuId;

/// 配置目录下的单实例锁文件名
pub const LOCK_FILE_NAME: &str = "web-console.lock";
/// 配置目录下记录当前控制台地址（含访问令牌）的文件名
pub const URL_FILE_NAME: &str = "web-console.url";
/// 配置目录下存放托盘资源（宿主配置与图标）的子目录名
pub const TRAY_RESOURCE_DIR_NAME: &str = "tray";
/// 覆盖伴生宿主可执行文件路径的环境变量，便于开发与测试
pub const TRAY_HOST_ENV: &str = "BLE_NOTIFICATION_SYNC_TRAY_HOST";
/// 伴生宿主可执行文件名：发布时与本程序同目录。
/// Windows 保持 `.bin` 后缀（宿主发布物即名 `.bin`）：仍是 PE 可执行文件，本程序按完整路径以子进程启动，
/// 避免绿色包里的用户直接双击运行
#[cfg(windows)]
pub const TRAY_HOST_FILE_NAME: &str = "simple-tray-host.bin";
/// 伴生宿主可执行文件名：发布时与本程序同目录
#[cfg(not(windows))]
pub const TRAY_HOST_FILE_NAME: &str = "simple-tray-host";
/// 集成方 Windows 安装包注册的 AppUserModelID：注册表里存在它时宿主启用 WinRT Toast
pub const APP_USER_MODEL_ID: &str = "com.ble-notification-sync-st.desktop";

/// 访问令牌的随机字节数：32 字节（256 位）转十六进制后为 64 个字符
const TOKEN_BYTES: usize = 32;
/// 已运行实例的地址文件等待上限：覆盖首个实例等待宿主首次就绪（15 秒）及写地址文件的启动窗口
pub const EXISTING_URL_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
/// 已运行实例的地址文件轮询间隔
const EXISTING_URL_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// 退出时等待宿主自行结束的上限
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 启动或运行失败
#[derive(Debug)]
pub enum AppError {
    /// 无法确定配置目录
    ConfigDir(String),
    /// 文件、监听端口或进程路径相关操作失败
    Io {
        operation: &'static str,
        source: io::Error,
    },
    /// 生成托盘资源失败
    TrayConfig(tray_config::TrayConfigError),
    /// 托盘宿主首次启动失败
    TrayHost(TrayHostError),
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigDir(message) => write!(f, "无法确定配置目录: {}", message),
            Self::Io { operation, source } => write!(f, "{}: {}", operation, source),
            Self::TrayConfig(error) => write!(f, "写入托盘资源失败: {}", error),
            Self::TrayHost(error) => write!(f, "托盘宿主启动失败: {}", error),
        }
    }
}

impl std::error::Error for AppError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ConfigDir(_) => None,
            Self::Io { source, .. } => Some(source),
            Self::TrayConfig(error) => Some(error),
            Self::TrayHost(error) => Some(error),
        }
    }
}

fn io_error(operation: &'static str, source: io::Error) -> AppError {
    AppError::Io { operation, source }
}

/// 单实例获取结果
#[derive(Debug)]
pub enum Instance {
    /// 本进程持有锁，是唯一实例
    Primary(InstanceLock),
    /// 已有实例在运行，附带其控制台地址文件路径
    Existing(PathBuf),
}

/// 主实例持有的单实例锁：离开作用域时释放锁并删除地址文件
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
    url_path: PathBuf,
}

impl InstanceLock {
    /// 控制台地址文件路径
    pub fn url_path(&self) -> &Path {
        &self.url_path
    }

    /// 把当前控制台地址写入地址文件
    pub fn write_url(&self, url: &str) -> io::Result<()> {
        write_console_url(&self.url_path, url)
    }

    /// 删除地址文件；文件不存在时视为已清理
    pub fn remove_url(&self) -> io::Result<()> {
        remove_console_url(&self.url_path)
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = remove_console_url(&self.url_path);
    }
}

/// 菜单点击处理结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuOutcome {
    /// 继续运行
    Continue,
    /// 进入退出流程
    Quit,
}

/// 运行 Web 控制台版后台进程。
///
/// 已有实例运行时读取其控制台地址并打开默认浏览器后返回成功；本进程是唯一实例时走完整
/// 启动、事件循环与退出清理流程
pub async fn run() -> Result<(), AppError> {
    let config_dir = config::config_dir().map_err(AppError::ConfigDir)?;
    let instance = match acquire_instance(&config_dir)
        .map_err(|error| io_error("获取单实例锁", error))?
    {
        Instance::Existing(url_path) => {
            open_existing_instance(&url_path).await;
            return Ok(());
        }
        Instance::Primary(instance) => instance,
    };
    run_primary(config_dir, instance).await
}

/// 获取单实例锁：配置目录下锁文件加独占文件锁，拿不到锁说明已有实例在运行
pub fn acquire_instance(config_dir: &Path) -> io::Result<Instance> {
    fs::create_dir_all(config_dir)?;
    let lock_path = config_dir.join(LOCK_FILE_NAME);
    let url_path = config_dir.join(URL_FILE_NAME);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    match file.try_lock() {
        Ok(()) => {
            // 上次进程可能没来得及清理地址文件：新实例就绪前先清掉，避免另一实例误用旧地址
            let _ = remove_console_url(&url_path);
            Ok(Instance::Primary(InstanceLock {
                _file: file,
                url_path,
            }))
        }
        Err(TryLockError::WouldBlock) => Ok(Instance::Existing(url_path)),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// 读取已运行实例的控制台地址文件
pub fn read_console_url(path: &Path) -> io::Result<String> {
    let content = fs::read_to_string(path)?;
    let url = content.trim();
    if url.is_empty() {
        Err(io::Error::new(ErrorKind::InvalidData, "控制台地址文件为空"))
    } else {
        Ok(url.to_string())
    }
}

/// 等待已运行实例写出控制台地址文件：首个实例拿到锁后到宿主首次就绪并写地址文件之间有启动窗口，
/// 第二个实例在 [`EXISTING_URL_WAIT_TIMEOUT`] 内轮询等待，超时返回 `TimedOut` 并附带最后一次错误
pub async fn wait_for_console_url(path: &Path) -> io::Result<String> {
    let deadline = Instant::now() + EXISTING_URL_WAIT_TIMEOUT;
    loop {
        let last_error = match read_console_url(path) {
            Ok(url) => return Ok(url),
            Err(error) => error,
        };
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!(
                    "等待已运行实例的控制台地址文件超时（{:?}）: {}",
                    EXISTING_URL_WAIT_TIMEOUT, last_error
                ),
            ));
        }
        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(EXISTING_URL_POLL_INTERVAL.min(remaining)).await;
    }
}

/// 写入控制台地址文件；Unix 下权限收紧为 0600（含访问令牌，只允许当前用户读取）
pub fn write_console_url(path: &Path, url: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 文件原本已存在时创建模式不生效：打开后显式收紧权限
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(url.as_bytes())?;
    file.flush()
}

/// 删除控制台地址文件；文件不存在时返回成功
pub fn remove_console_url(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// 用默认浏览器打开控制台地址；不等待启动器退出
pub fn open_console_url(url: &str) -> io::Result<()> {
    open::that_detached(url)
}

async fn open_existing_instance(url_path: &Path) {
    match wait_for_console_url(url_path).await {
        Ok(url) => {
            if let Err(error) = open_console_url(&url) {
                eprintln!("打开已运行实例的控制台失败（{}）: {}", url, error);
            }
        }
        Err(error) => eprintln!(
            "等待已运行实例的控制台地址失败（{}）: {}",
            url_path.display(),
            error
        ),
    }
}

/// 生成控制台访问令牌：32 字节系统随机数的十六进制串（64 个字符）
pub fn generate_token() -> String {
    let mut bytes = [0u8; TOKEN_BYTES];
    let mut rng = rand::rngs::OsRng;
    rng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// 拼出控制台地址：仅回环地址并携带访问令牌
pub fn console_url(port: u16, token: &str) -> String {
    format!("http://127.0.0.1:{}/?token={}", port, token)
}

/// 计算伴生宿主路径：环境变量覆盖优先，否则取与当前可执行文件同目录的宿主文件
pub fn tray_host_path_from(current_exe: &Path, override_path: Option<&OsStr>) -> PathBuf {
    if let Some(path) = override_path.filter(|path| !path.is_empty()) {
        return PathBuf::from(path);
    }
    match current_exe.parent() {
        Some(dir) => dir.join(TRAY_HOST_FILE_NAME),
        None => PathBuf::from(TRAY_HOST_FILE_NAME),
    }
}

/// 当前进程应拉起的伴生宿主路径
pub fn tray_host_path() -> io::Result<PathBuf> {
    let current_exe = std::env::current_exe()?;
    let override_path = std::env::var_os(TRAY_HOST_ENV).filter(|value| !value.is_empty());
    Ok(tray_host_path_from(&current_exe, override_path.as_deref()))
}

/// AUMID 已注册时返回传给宿主的 AUMID；未注册（绿色包）返回 None，宿主沿用经典托盘气泡
pub fn host_aumid(registered: bool) -> Option<String> {
    registered.then(|| APP_USER_MODEL_ID.to_string())
}

/// 查询 Windows 上 APP_USER_MODEL_ID 是否已注册（安装包写入的 AppUserModelId 注册表项是否存在）。
/// 未注册的 AUMID 会被 WinRT 接受但不显示通知，因此未确认注册时不传；其他平台没有该路径，恒为 None
pub fn query_host_aumid() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let key = format!(
            r"HKCU\Software\Classes\AppUserModelId\{}",
            APP_USER_MODEL_ID
        );
        let registered = std::process::Command::new("reg")
            .args(["query", &key])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        host_aumid(registered)
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// 创建核心之前的初始勾选态：服务尚未启动，静默与自启动取自持久化配置。
/// 读取自启动状态（Windows 上会拉起 `reg query`）与配置文件的同步 IO 放进阻塞线程
pub async fn initial_menu_checks() -> TrayMenuChecks {
    let checks = tokio::task::spawn_blocking(|| TrayMenuChecks {
        service_running: false,
        autostart: storage::get_autostart().unwrap_or(false),
        silent: config::load_silent_mode(),
    })
    .await;
    checks.unwrap_or_else(|error| {
        eprintln!("读取托盘初始勾选态的后台任务失败: {}", error);
        TrayMenuChecks::default()
    })
}

/// 查询开机自启动状态：Windows 上会同步拉起 `reg query` 子进程，放进阻塞线程
async fn query_autostart() -> bool {
    match tokio::task::spawn_blocking(|| storage::get_autostart().unwrap_or(false)).await {
        Ok(autostart) => autostart,
        Err(error) => {
            eprintln!("查询开机自启动状态的后台任务失败: {}", error);
            false
        }
    }
}

/// 核心当前的三个菜单勾选态
pub async fn current_menu_checks(core: &CoreHandle) -> TrayMenuChecks {
    TrayMenuChecks {
        service_running: core.is_service_running(),
        autostart: query_autostart().await,
        silent: core.silent_mode().unwrap_or(false),
    }
}

/// 按菜单顺序把三个复选项的勾选态回写给宿主；单项失败只记录日志，不中断其余项
pub async fn apply_menu_checks(tray: &TrayHost, checks: TrayMenuChecks) {
    let items = [
        (TrayMenuId::BleService, checks.service_running),
        (TrayMenuId::Autostart, checks.autostart),
        (TrayMenuId::Silent, checks.silent),
    ];
    for (id, checked) in items {
        if let Err(error) = tray.set_checked(id, checked).await {
            eprintln!("回写托盘菜单 {} 勾选态失败: {}", id.as_str(), error);
        }
    }
}

/// 按核心当前状态回写三个复选项的勾选态
pub async fn sync_menu_checks(tray: &TrayHost, core: &CoreHandle) {
    let checks = current_menu_checks(core).await;
    apply_menu_checks(tray, checks).await;
}

/// 回写托盘“启动服务”勾选态；失败只记录日志
async fn sync_ble_service_checked(tray: &TrayHost, running: bool) {
    if let Err(error) = tray.set_checked(TrayMenuId::BleService, running).await {
        eprintln!("同步托盘菜单 ble_service 勾选态失败: {}", error);
    }
}

/// 处理一次托盘菜单点击：BLE 服务按宿主携带的勾选态启停（未携带时取反），
/// 自启动与静默开关切换后回写实际状态，退出项交由调用方收尾。
/// 全部勾选态回写都由调用方在核心事件循环内串行执行，点击路径复读核心状态作为回写值
pub async fn handle_menu_click(
    tray: &TrayHost,
    core: &CoreHandle,
    id: TrayMenuId,
    checked: Option<bool>,
) -> MenuOutcome {
    match id {
        TrayMenuId::BleService => {
            let target = checked.unwrap_or_else(|| !core.is_service_running());
            core.set_service_running(target);
            // 复读核心真实状态：同步失败或未发生状态变化时纠正宿主本地翻转；
            // 状态变化产生的 BleStatus 事件会在主事件循环内按顺序继续同步最终状态
            let actual = core.is_service_running();
            sync_ble_service_checked(tray, actual).await;
            MenuOutcome::Continue
        }
        TrayMenuId::Autostart => {
            let core_for_toggle = core.clone();
            let actual =
                match tokio::task::spawn_blocking(move || core_for_toggle.toggle_autostart()).await
                {
                    Ok(actual) => actual,
                    Err(error) => {
                        eprintln!("切换开机自启动的后台任务失败: {}", error);
                        false
                    }
                };
            if let Err(error) = tray.set_checked(TrayMenuId::Autostart, actual).await {
                eprintln!("回写托盘菜单 autostart 勾选态失败: {}", error);
            }
            MenuOutcome::Continue
        }
        TrayMenuId::Silent => {
            let core_for_toggle = core.clone();
            let actual =
                match tokio::task::spawn_blocking(move || core_for_toggle.toggle_silent_mode())
                    .await
                {
                    Ok(actual) => actual,
                    Err(error) => {
                        eprintln!("切换静默启动的后台任务失败: {}", error);
                        core.silent_mode().unwrap_or(false)
                    }
                };
            if let Err(error) = tray.set_checked(TrayMenuId::Silent, actual).await {
                eprintln!("回写托盘菜单 silent 勾选态失败: {}", error);
            }
            MenuOutcome::Continue
        }
        TrayMenuId::Quit => MenuOutcome::Quit,
    }
}

async fn run_primary(config_dir: PathBuf, instance: InstanceLock) -> Result<(), AppError> {
    let token = generate_token();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|error| io_error("绑定控制台监听端口", error))?;
    let port = listener
        .local_addr()
        .map_err(|error| io_error("读取控制台监听端口", error))?
        .port();
    let url = console_url(port, &token);

    // 托盘配置要在拉起宿主之前写好：初始勾选态取自核心初始状态（服务未运行，开关取自持久化配置）
    let checks = initial_menu_checks().await;
    let tray_resource_dir = config_dir.join(TRAY_RESOURCE_DIR_NAME);
    let config_url = url.clone();
    // 托盘资源写盘是同步文件 IO，放进阻塞线程，不占 tokio worker
    let config_path = tokio::task::spawn_blocking(move || {
        tray_config::write(&tray_resource_dir, &config_url, checks)
    })
    .await
    .map_err(|error| io_error("生成托盘资源", io::Error::other(error)))?
    .map_err(AppError::TrayConfig)?;
    let host_path = tray_host_path().map_err(|error| io_error("获取托盘宿主路径", error))?;
    // 查询 AUMID 注册（Windows 上会拉起 reg query）是同步 IO，放进阻塞线程
    let aumid = match tokio::task::spawn_blocking(query_host_aumid).await {
        Ok(aumid) => aumid,
        Err(error) => {
            eprintln!("查询 AppUserModelID 注册状态的后台任务失败: {}", error);
            None
        }
    };
    let tray = TrayHost::start(TrayHostLaunch {
        host_path,
        config_path,
        aumid,
    })
    .await
    .map_err(AppError::TrayHost)?;
    let mut host_events = tray.subscribe();

    // 核心的通知出口依赖已就绪的宿主客户端，因此核心在宿主首次就绪后创建
    let notifier = Arc::new(TrayHostNotifier::new(tray.clone(), Handle::current()));
    let core = CoreHandle::new(notifier, Handle::current());
    let mut core_status_events = core.events().subscribe();
    let core_log_task = spawn_core_log_forwarder(&core);

    // 首次就绪不作为事件发出，由下面的回写把菜单同步到核心当前状态
    sync_menu_checks(&tray, &core).await;

    let server = ConsoleServer::new(core.clone(), token);
    let server_task = tokio::spawn(async move {
        if let Err(error) = server.serve(listener).await {
            eprintln!("控制台服务异常退出: {}", error);
        }
    });

    if let Err(error) = instance.write_url(&url) {
        cleanup(&core, &tray, &instance, server_task, core_log_task).await;
        return Err(io_error("写入控制台地址文件", error));
    }

    apply_startup_behavior(&core, &url);

    // 全部托盘勾选态回写都在本循环内串行执行：宿主事件与核心 BLE 状态事件按到达顺序处理，
    // 点击路径与事件转发不会并发写入而让旧值覆盖最终状态
    let mut core_events_open = true;
    loop {
        tokio::select! {
            event = host_events.recv() => match event {
                Ok(TrayHostEvent::MenuClick { id, checked }) => {
                    if handle_menu_click(&tray, &core, id, checked).await == MenuOutcome::Quit {
                        break;
                    }
                }
                Ok(TrayHostEvent::Ready { pid, protocol }) => {
                    eprintln!("托盘宿主已重新就绪: pid={}, protocol={}", pid, protocol);
                    sync_menu_checks(&tray, &core).await;
                }
                Ok(TrayHostEvent::Unavailable { reason }) => {
                    eprintln!("托盘宿主不可用: {}", reason);
                }
                Ok(TrayHostEvent::HostError {
                    code,
                    message,
                    fatal,
                }) => {
                    let level = if fatal { "致命错误" } else { "错误" };
                    eprintln!("托盘宿主{} {}: {}", level, code, message);
                }
                Ok(TrayHostEvent::HostLog(line)) => eprintln!("[tray-host] {}", line),
                Err(RecvError::Lagged(skipped)) => {
                    eprintln!("托盘宿主事件积压，丢弃 {} 条", skipped);
                }
                Err(RecvError::Closed) => break,
            },
            event = core_status_events.recv(), if core_events_open => match event {
                Ok(CoreEvent::BleStatus(_)) => {
                    // 事件可能已滞后于核心最新状态：回写前复读核心状态，避免旧值覆盖后续复位
                    sync_ble_service_checked(&tray, core.is_service_running()).await;
                }
                Ok(_) => {}
                Err(RecvError::Lagged(skipped)) => {
                    eprintln!("核心状态事件积压，丢弃 {} 条，按当前状态补同步", skipped);
                    sync_ble_service_checked(&tray, core.is_service_running()).await;
                }
                Err(RecvError::Closed) => {
                    core_events_open = false;
                    eprintln!("核心事件总线已关闭，不再同步托盘“启动服务”勾选");
                }
            },
        }
    }

    cleanup(&core, &tray, &instance, server_task, core_log_task).await;
    Ok(())
}

/// 启动行为：静默模式直接启动 BLE 服务且不弹页面，否则用默认浏览器打开控制台且不自动起服务
fn apply_startup_behavior(core: &CoreHandle, url: &str) {
    match core.silent_mode() {
        Ok(true) => {
            if let Err(error) = core.start_service() {
                eprintln!("静默启动 BLE 服务失败: {}", error);
            }
        }
        Ok(false) => open_console_in_browser(url),
        Err(error) => {
            eprintln!("读取静默模式失败，按非静默启动处理: {}", error);
            open_console_in_browser(url);
        }
    }
}

fn open_console_in_browser(url: &str) {
    if let Err(error) = open_console_url(url) {
        eprintln!("打开默认浏览器失败（{}）: {}", url, error);
    }
}

/// 把核心事件中的日志转发到 stderr：无控制台窗口时标准库会静默丢弃输出
fn spawn_core_log_forwarder(core: &CoreHandle) -> JoinHandle<()> {
    let mut events = core.events().subscribe();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(CoreEvent::Log(message)) => eprintln!("{}", message),
                Ok(CoreEvent::BleStatus(_)) | Ok(CoreEvent::DeviceRegistered(_)) => {}
                Err(RecvError::Lagged(skipped)) => {
                    eprintln!("核心事件积压，丢弃 {} 条", skipped);
                }
                Err(RecvError::Closed) => break,
            }
        }
    })
}

/// 退出清理：停止 BLE 服务、删除地址文件、请求宿主退出并等待其结束（设上限），最后收尾后台任务
async fn cleanup(
    core: &CoreHandle,
    tray: &TrayHost,
    instance: &InstanceLock,
    server_task: JoinHandle<()>,
    core_log_task: JoinHandle<()>,
) {
    core.set_service_running(false);
    if let Err(error) = instance.remove_url() {
        eprintln!("删除控制台地址文件失败: {}", error);
    }
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, tray.shutdown()).await {
        Ok(()) => {}
        Err(_) => eprintln!("等待托盘宿主退出超时（{:?}），继续退出", SHUTDOWN_TIMEOUT),
    }
    server_task.abort();
    core_log_task.abort();
    let _ = server_task.await;
    let _ = core_log_task.await;
}
