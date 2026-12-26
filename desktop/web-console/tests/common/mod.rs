#![allow(dead_code)]

//! `ble-notification-sync-web` 集成测试公共夹具：
//! - 隔离临时目录（每个用例一份，绝不触碰真实用户目录）
//! - 假宿主的启动、控制文件追加与交互记录读取
//! - 事件与文件轮询等待、进程存活检查
//! - 通知图标用例所需的 `HOME` / `APPDATA` 隔离

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tokio::sync::broadcast::Receiver;

use ble_notification_sync_web::tray_host::{
    TrayHost, TrayHostEvent, TrayHostLaunch, TrayHostTiming,
};

/// 单次事件等待的宽松上限
pub const EVENT_TIMEOUT: Duration = Duration::from_secs(5);

/// 一次假宿主启动记录
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartRecord {
    pub pid: u32,
    pub config: String,
}

/// 每个用例独立的临时目录，用例结束时清理
pub struct TestDir {
    root: PathBuf,
}

impl TestDir {
    pub fn new(tag: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "ble-web-test-{}-{}-{}",
            tag,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("创建测试临时目录失败");
        Self { root }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("tray-config.json")
    }

    pub fn fake_launch(&self) -> TrayHostLaunch {
        TrayHostLaunch {
            host_path: fake_host_path(),
            config_path: self.config_path(),
            aumid: None,
        }
    }

    /// 向控制文件追加一行：`@<代际> <命令>` 只对该代际生效，无前缀对所有代际生效
    pub fn control(&self, command: &str) {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("control.txt"))
            .expect("打开控制文件失败");
        writeln!(file, "{}", command).expect("写入控制文件失败");
        file.flush().expect("刷新控制文件失败");
    }

    /// 全部启动记录（按代际顺序，下标 0 即第 1 代）
    pub fn starts(&self) -> Vec<StartRecord> {
        let content = fs::read_to_string(self.root.join("starts.log")).unwrap_or_default();
        content
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                let (pid, config) = line.split_once('\t').unwrap_or((line, ""));
                StartRecord {
                    pid: pid.parse().expect("starts.log 中的 pid 应为数字"),
                    config: config.to_string(),
                }
            })
            .collect()
    }

    /// 第 `generation` 代（从 1 开始）收到的 stdin 原文行
    pub fn received_lines(&self, generation: usize) -> Vec<String> {
        let path = self.root.join(format!("received.{}.log", generation));
        let content = fs::read_to_string(path).unwrap_or_default();
        content
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    }

    pub fn stopped_marker(&self, generation: usize) -> PathBuf {
        self.root.join(format!("stopped.{}", generation))
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 同包构建出的假宿主示例可执行文件：集成测试位于 `<profile>/deps/`，示例位于 `<profile>/examples/`
pub fn fake_host_path() -> PathBuf {
    let executable = std::env::current_exe().expect("获取当前测试程序路径失败");
    let profile_dir = executable
        .parent()
        .and_then(Path::parent)
        .expect("测试程序应位于 target/<profile>/deps 下");
    let path = profile_dir
        .join("examples")
        .join(format!("fake_tray_host{}", std::env::consts::EXE_SUFFIX));
    assert!(
        path.exists(),
        "假宿主可执行文件不存在: {}（cargo test 应同时构建 examples/fake_tray_host）",
        path.display()
    );
    path
}

/// 常规时序：就绪与请求超时足够短，同时给事件观察留足余量
pub fn fast_timing() -> TrayHostTiming {
    TrayHostTiming {
        ready_timeout: Duration::from_millis(800),
        request_timeout: Duration::from_millis(400),
        reconnect_backoff: vec![Duration::from_millis(60)],
        backoff_reset_after: Duration::from_secs(5),
        shutdown_grace: Duration::from_millis(400),
    }
}

/// 以给定时序启动假宿主；要求首次就绪成功
pub async fn start_fake(dir: &TestDir, timing: TrayHostTiming) -> TrayHost {
    match TrayHost::start_with_timing(dir.fake_launch(), timing).await {
        Ok(host) => host,
        Err(error) => panic!("假宿主首次启动应成功，实际失败: {}", error),
    }
}

/// 从事件流取一条事件
pub async fn recv_event(rx: &mut Receiver<TrayHostEvent>, timeout: Duration) -> TrayHostEvent {
    match tokio::time::timeout(timeout, rx.recv()).await {
        Ok(Ok(event)) => event,
        Ok(Err(error)) => panic!("事件通道已关闭: {}", error),
        Err(_) => panic!("等待宿主事件超时"),
    }
}

/// 轮询等待条件成立
pub async fn wait_until(timeout: Duration, what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("等待超时: {}", what);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// 等待某一代假宿主收到至少 `count` 行 stdin，并返回当前全部行
pub async fn wait_for_received(
    dir: &TestDir,
    generation: usize,
    count: usize,
    timeout: Duration,
) -> Vec<String> {
    wait_until(
        timeout,
        &format!("第 {} 代宿主收到 {} 行", generation, count),
        || dir.received_lines(generation).len() >= count,
    )
    .await;
    dir.received_lines(generation)
}

/// 等待某代假宿主写出停止标记（收到 shutdown 后）
pub async fn wait_for_stopped(dir: &TestDir, generation: usize, timeout: Duration) {
    wait_until(
        timeout,
        &format!("第 {} 代宿主停止", generation),
        || dir.stopped_marker(generation).exists(),
    )
    .await;
}

/// 等待第 `generation` 代启动记录出现
pub async fn wait_for_started(
    dir: &TestDir,
    generation: usize,
    timeout: Duration,
) -> Vec<StartRecord> {
    wait_until(
        timeout,
        &format!("第 {} 代宿主启动", generation),
        || dir.starts().len() >= generation,
    )
    .await;
    dir.starts()
}

/// 进程是否仍存活（用于验证退出/强杀）
pub fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {}", pid), "/NH"])
            .output();
        match output {
            Ok(output) => {
                let text = String::from_utf8_lossy(&output.stdout);
                text.contains(&pid.to_string())
            }
            Err(_) => false,
        }
    }
}

/// 把 `HOME` 与 `APPDATA` 指向隔离临时目录，串行化依赖用户配置目录的用例
pub struct IsolatedHome {
    root: PathBuf,
    previous_home: Option<OsString>,
    previous_appdata: Option<OsString>,
    _lock: MutexGuard<'static, ()>,
}

static HOME_ENV_LOCK: Mutex<()> = Mutex::new(());

impl IsolatedHome {
    pub fn acquire(tag: &str) -> Self {
        let lock = HOME_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "ble-web-home-{}-{}-{}",
            tag,
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("创建隔离 HOME 目录失败");

        let previous_home = std::env::var_os("HOME");
        let previous_appdata = std::env::var_os("APPDATA");
        std::env::set_var("HOME", &root);
        std::env::set_var("APPDATA", &root);

        Self {
            root,
            previous_home,
            previous_appdata,
            _lock: lock,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 与被测 `config` 模块的路径规则独立书写：Windows 用 APPDATA 下的 ble-notification-sync，
    /// 其余用 HOME/.config/ble-notification-sync
    pub fn config_dir(&self) -> PathBuf {
        if cfg!(windows) {
            self.root.join("ble-notification-sync")
        } else {
            self.root
                .join(".config")
                .join("ble-notification-sync")
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir().join("config.json")
    }

    /// 与被测 `config` 模块的路径规则独立书写：Windows 用 APPDATA，其余用 HOME/.config
    pub fn icons_dir(&self) -> PathBuf {
        if cfg!(windows) {
            self.root.join("ble-notification-sync").join("icons")
        } else {
            self.root
                .join(".config")
                .join("ble-notification-sync")
                .join("icons")
        }
    }
}

impl Drop for IsolatedHome {
    fn drop(&mut self) {
        match &self.previous_home {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
        match &self.previous_appdata {
            Some(value) => std::env::set_var("APPDATA", value),
            None => std::env::remove_var("APPDATA"),
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 复制假宿主可执行文件为给定名称的外部命令垫片（reg、浏览器启动器等）
pub fn install_shims(shim_dir: &Path, names: &[&str]) {
    fs::create_dir_all(shim_dir).expect("创建垫片目录失败");
    let source = fake_host_path();
    for name in names {
        let destination = shim_dir.join(name);
        fs::copy(&source, &destination).expect("复制垫片可执行文件失败");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))
                .expect("设置垫片可执行权限失败");
        }
    }
}

/// 环境变量 `PATH` 前插入垫片目录后的值，原 PATH 保持在后
pub fn path_with_shim_dir(shim_dir: &Path) -> OsString {
    let current = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![shim_dir.to_path_buf()];
    paths.extend(std::env::split_paths(&current));
    std::env::join_paths(paths).expect("拼接 PATH 失败")
}

/// 各平台 `open` crate 可能拉起的浏览器启动器名称
pub fn launcher_shim_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["powershell.exe", "explorer.exe", "winebrowser.exe"]
    } else {
        &["powershell.exe", "xdg-open", "gio", "gnome-open", "kde-open", "wslview"]
    }
}

/// 注册表命令名（Windows 为 reg.exe）
pub fn reg_shim_name() -> &'static str {
    if cfg!(windows) {
        "reg.exe"
    } else {
        "reg"
    }
}

/// 同包构建出的 Web 控制台可执行文件：集成测试位于 `<profile>/deps/`，二进制位于 `<profile>/`
pub fn app_binary_path() -> PathBuf {
    let executable = std::env::current_exe().expect("获取当前测试程序路径失败");
    let profile_dir = executable
        .parent()
        .and_then(Path::parent)
        .expect("测试程序应位于 target/<profile>/deps 下");
    let path = profile_dir.join(format!(
        "ble-notification-sync-web{}",
        std::env::consts::EXE_SUFFIX
    ));
    assert!(
        path.exists(),
        "Web 控制台可执行文件不存在: {}（cargo test 应同时构建二进制目标）",
        path.display()
    );
    path
}

static AUTOSTART_ENV_LOCK: Mutex<()> = Mutex::new(());

/// 放在目标可执行文件同目录的 `reg` 垫片：Windows 的 CreateProcess/SearchPath 会先查
/// 应用加载目录再查系统目录，放在这里才能盖过 System32 的真实 reg.exe
pub struct RegShimInDir {
    path: PathBuf,
}

impl RegShimInDir {
    fn install(dir: &Path) -> Self {
        let path = dir.join(reg_shim_name());
        fs::create_dir_all(dir).expect("创建 reg 垫片目标目录失败");
        fs::copy(fake_host_path(), &path).expect("复制 reg 垫片失败");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .expect("设置 reg 垫片可执行权限失败");
        }
        Self { path }
    }
}

impl Drop for RegShimInDir {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

static SHARED_REG_SHIMS: Mutex<Vec<(PathBuf, std::sync::Weak<RegShimInDir>)>> =
    Mutex::new(Vec::new());

/// 在同一目录共享同一个 `reg` 垫片：并发用例各自持有 Arc，最后一个释放时删除垫片
pub fn acquire_reg_shim_in_dir(dir: &Path) -> std::sync::Arc<RegShimInDir> {
    let mut shims = SHARED_REG_SHIMS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some((_, weak)) = shims.iter().find(|(existing, _)| existing == dir) {
        if let Some(shim) = weak.upgrade() {
            return shim;
        }
    }
    let shim = std::sync::Arc::new(RegShimInDir::install(dir));
    shims.retain(|(_, weak)| weak.upgrade().is_some());
    shims.push((dir.to_path_buf(), std::sync::Arc::downgrade(&shim)));
    shim
}

/// 控制开机自启动相关的进程环境：Windows 上把假 `reg.exe` 放到当前测试可执行文件同目录，
/// 并按环境变量设置查询/写入结果，确保测试既不读取也不改动真实注册表；
/// 非 Windows 只持有环境锁，让相关用例串行执行
pub struct AutostartGuard {
    _lock: MutexGuard<'static, ()>,
    #[cfg(windows)]
    _reg_shim: std::sync::Arc<RegShimInDir>,
    #[cfg(windows)]
    reg_state_dir: TestDir,
    #[cfg(windows)]
    reg_log: PathBuf,
    #[cfg(windows)]
    previous_reg_vars: Vec<(&'static str, Option<OsString>)>,
}

impl AutostartGuard {
    pub fn acquire(tag: &str) -> Self {
        let lock = AUTOSTART_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        #[cfg(windows)]
        {
            let test_exe = std::env::current_exe().expect("获取当前测试程序路径失败");
            let test_dir = test_exe
                .parent()
                .expect("测试程序应有父目录")
                .to_path_buf();
            let _reg_shim = acquire_reg_shim_in_dir(&test_dir);
            let reg_state_dir = TestDir::new(&format!("{}-reg-state", tag));
            let reg_log = reg_state_dir.path().join("reg.calls.log");
            let mut previous_reg_vars = Vec::new();
            for name in ["FAKE_REG_QUERY", "FAKE_REG_WRITE_FAIL", "FAKE_REG_LOG"] {
                previous_reg_vars.push((name, std::env::var_os(name)));
            }
            std::env::set_var("FAKE_REG_QUERY", "absent");
            std::env::set_var("FAKE_REG_WRITE_FAIL", "0");
            std::env::set_var("FAKE_REG_LOG", &reg_log);
            Self {
                _lock: lock,
                _reg_shim,
                reg_state_dir,
                reg_log,
                previous_reg_vars,
            }
        }
        #[cfg(not(windows))]
        {
            let _ = tag;
            Self { _lock: lock }
        }
    }

    /// 设置假 `reg query` 是否报告已存在自启动项
    pub fn set_query_present(&self, present: bool) {
        #[cfg(windows)]
        std::env::set_var("FAKE_REG_QUERY", if present { "present" } else { "absent" });
        #[cfg(not(windows))]
        let _ = present;
    }

    /// 设置假 `reg add/delete` 是否失败
    pub fn set_write_fail(&self, fail: bool) {
        #[cfg(windows)]
        std::env::set_var("FAKE_REG_WRITE_FAIL", if fail { "1" } else { "0" });
        #[cfg(not(windows))]
        let _ = fail;
    }

    /// 假 `reg` 命令收到的调用记录（每行一条参数串）
    pub fn reg_calls(&self) -> Vec<String> {
        #[cfg(windows)]
        {
            fs::read_to_string(&self.reg_log)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
        #[cfg(not(windows))]
        {
            Vec::new()
        }
    }
}

#[cfg(windows)]
impl Drop for AutostartGuard {
    fn drop(&mut self) {
        for (name, value) in &self.previous_reg_vars {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        // _reg_shim 与 reg_state_dir 由字段析构清理
        let _ = &self._reg_shim;
        let _ = &self.reg_state_dir;
    }
}
