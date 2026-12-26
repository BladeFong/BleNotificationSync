//! 启动流程的端到端验证：以真实可执行文件、假托盘宿主与外部命令垫片运行，
//! 覆盖地址文件、单实例与启动窗口、控制台服务、菜单回写、宿主事件/重连、退出清理与启动失败。

mod common;

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use common::{
    app_binary_path, fake_host_path, install_shims, launcher_shim_names, path_with_shim_dir,
    process_alive, TestDir,
};
use serde_json::Value;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

fn config_dir_for(root: &Path) -> PathBuf {
    if cfg!(windows) {
        root.join("ble-notification-sync")
    } else {
        root.join(".config").join("ble-notification-sync")
    }
}

fn poll_until(timeout: Duration, what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if check() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("等待超时: {}", what);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn append_line(path: &Path, line: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建目录失败");
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("打开追加文件失败");
    writeln!(file, "{}", line).expect("写入追加文件失败");
    file.flush().expect("刷新追加文件失败");
}

/// 假宿主按历史记录读取 `starts.log`，返回 (pid, config)
fn starts(state_dir: &Path) -> Vec<(u32, String)> {
    let content = fs::read_to_string(state_dir.join("starts.log")).unwrap_or_default();
    content
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (pid, config) = line.split_once('\t').unwrap_or((line, ""));
            (pid.parse().expect("starts.log 中 pid 应为数字"), config.to_string())
        })
        .collect()
}

fn received_lines(state_dir: &Path, generation: usize) -> Vec<String> {
    fs::read_to_string(state_dir.join(format!("received.{}.log", generation)))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn stopped_marker(state_dir: &Path, generation: usize) -> bool {
    state_dir.join(format!("stopped.{}", generation)).exists()
}

fn update_line(id: &str, checked: bool) -> String {
    format!(r#"{{"type":"update","id":"{}","checked":{}}}"#, id, checked)
}

fn opened_urls(log: &Path) -> Vec<String> {
    let content = fs::read_to_string(log).unwrap_or_default();
    content
        .lines()
        .flat_map(|line| line.split('\t'))
        .filter(|token| token.starts_with("http://") || token.starts_with("https://"))
        .map(str::to_string)
        .collect()
}

/// 一次启动的隔离环境：临时 HOME/APPDATA、假宿主状态目录、垫片目录与运行记录
struct AppHarness {
    dir: TestDir,
    shim_dir: PathBuf,
    reg_log: PathBuf,
    _reg_shim: Option<std::sync::Arc<common::RegShimInDir>>,
}

impl AppHarness {
    fn new(tag: &str) -> Self {
        let dir = TestDir::new(tag);
        let shim_dir = dir.path().join("shims");
        install_shims(&shim_dir, launcher_shim_names());
        let reg_log = dir.path().join("reg.log");
        // Windows 上子进程按应用目录优先查找可执行文件，假 reg 必须放在控制台可执行文件同目录
        let _reg_shim = if cfg!(windows) {
            let app_dir = app_binary_path()
                .parent()
                .expect("Web 控制台可执行文件应有父目录")
                .to_path_buf();
            Some(common::acquire_reg_shim_in_dir(&app_dir))
        } else {
            None
        };
        Self {
            dir,
            shim_dir,
            reg_log,
            _reg_shim,
        }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn config_dir(&self) -> PathBuf {
        config_dir_for(self.root())
    }

    fn url_path(&self) -> PathBuf {
        self.config_dir().join("web-console.url")
    }

    fn config_file(&self) -> PathBuf {
        self.config_dir().join("config.json")
    }

    fn tray_config_path(&self) -> PathBuf {
        self.config_dir().join("tray").join("tray-config.json")
    }

    fn host_state_dir(&self) -> PathBuf {
        self.config_dir().join("tray")
    }

    fn write_control(&self, command: &str) {
        append_line(&self.host_state_dir().join("control.txt"), command);
    }

    fn spawn(&self, tag: &str) -> AppProcess {
        let open_log = self.root().join(format!("open-{}.log", tag));
        let stdout_log = self.root().join(format!("stdout-{}.log", tag));
        let stderr_log = self.root().join(format!("stderr-{}.log", tag));
        let mut command = Command::new(app_binary_path());
        command
            .current_dir(self.root())
            .env("HOME", self.root())
            .env("APPDATA", self.root())
            .env("BLE_NOTIFICATION_SYNC_TRAY_HOST", fake_host_path())
            .env("PATH", path_with_shim_dir(&self.shim_dir))
            .env("FAKE_OPEN_LOG", &open_log)
            .env("FAKE_REG_QUERY", "absent")
            .env("FAKE_REG_WRITE_FAIL", "0")
            .env("FAKE_REG_LOG", &self.reg_log)
            .env_remove("WINEPREFIX")
            .env_remove("WINELOADER")
            .env_remove("WINEDEBUG")
            .stdin(Stdio::null())
            .stdout(Stdio::from(
                File::create(&stdout_log).expect("创建子进程 stdout 文件失败"),
            ))
            .stderr(Stdio::from(
                File::create(&stderr_log).expect("创建子进程 stderr 文件失败"),
            ));
        let child = command.spawn().expect("拉起 Web 控制台可执行文件失败");
        AppProcess {
            child: Some(child),
            open_log,
            stderr_log,
        }
    }

    fn url(&self, timeout: Duration) -> String {
        let path = self.url_path();
        poll_until(timeout, "地址文件出现", || path.is_file());
        fs::read_to_string(&path).expect("读取地址文件失败")
    }

    fn wait_for_received(&self, generation: usize, count: usize, timeout: Duration) -> Vec<String> {
        poll_until(timeout, &format!("第 {} 代宿主收到 {} 行", generation, count), || {
            received_lines(&self.host_state_dir(), generation).len() >= count
        });
        received_lines(&self.host_state_dir(), generation)
    }

    fn wait_for_starts(&self, count: usize, timeout: Duration) -> Vec<(u32, String)> {
        poll_until(timeout, &format!("第 {} 代宿主启动", count), || {
            starts(&self.host_state_dir()).len() >= count
        });
        starts(&self.host_state_dir())
    }
}

struct AppProcess {
    child: Option<Child>,
    open_log: PathBuf,
    stderr_log: PathBuf,
}

impl AppProcess {
    fn opened_urls(&self) -> Vec<String> {
        opened_urls(&self.open_log)
    }

    fn wait_for_open_url(&self, url: &str, timeout: Duration) -> Vec<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let urls = self.opened_urls();
            if urls.iter().any(|opened| opened == url) {
                return urls;
            }
            if Instant::now() >= deadline {
                panic!(
                    "等待假启动器记录 {} 超时；实际记录: {:?}；stderr: {}",
                    url,
                    urls,
                    self.stderr()
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr_log).unwrap_or_default()
    }

    fn wait_stderr_contains(&self, needle: &str, timeout: Duration) {
        poll_until(timeout, &format!("stderr 包含 {:?}", needle), || {
            self.stderr().contains(needle)
        });
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            let Some(child) = self.child.as_mut() else {
                return None;
            };
            match child.try_wait().expect("查询子进程状态失败") {
                Some(status) => {
                    self.child = None;
                    return Some(status);
                }
                None => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for AppProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

/// 从控制台地址解析端口与令牌
fn parse_console_url(url: &str) -> (u16, String) {
    let rest = url
        .strip_prefix("http://127.0.0.1:")
        .unwrap_or_else(|| panic!("控制台地址应只使用回环地址: {}", url));
    let (port, query) = rest
        .split_once("/?token=")
        .unwrap_or_else(|| panic!("控制台地址缺少令牌查询参数: {}", url));
    (
        port.parse().expect("控制台地址端口应为数字"),
        query.to_string(),
    )
}

/// 向本地控制台发送一次带 Bearer 令牌的 GET 请求
fn http_get(port: u16, path: &str, token: &str) -> String {
    let addr: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("连接控制台端口失败");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
        path, port, token
    );
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn spawn_first_ready(harness: &AppHarness, tag: &str) -> (AppProcess, String) {
    let app = harness.spawn(tag);
    let url = harness.url(STARTUP_TIMEOUT);
    app.wait_for_open_url(&url, STARTUP_TIMEOUT);
    harness.wait_for_received(1, 3, STARTUP_TIMEOUT);
    (app, url)
}

fn quit(app: &mut AppProcess, harness: &AppHarness) {
    harness.write_control("@1 click quit");
    // 若宿主发生过重连，控制文件最后一行无作用域命令对所有代际生效
    harness.write_control("click quit");
    let status = app
        .wait_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("退出超时；stderr: {}", app.stderr()));
    assert!(status.success(), "点击退出后进程应以 0 退出: {}", status);
}

#[test]
fn binary_startup_serves_console_writes_url_and_quit_cleans_up() {
    let harness = AppHarness::new("e2e-startup");
    let mut app = harness.spawn("first");

    let url = harness.url(STARTUP_TIMEOUT);
    let (port, token) = parse_console_url(&url);
    assert!(port > 0, "应使用系统分配的端口");
    assert_eq!(token.len(), 64, "令牌应为 64 个十六进制字符: {}", token);
    assert!(
        token
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
        "令牌应为小写十六进制: {}",
        token
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(harness.url_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "运行中地址文件权限应为 0600");
    }

    // 托盘配置应在宿主启动前写好：菜单 URL 指向实际控制台地址，初始勾选态取自持久化配置
    let tray_config_path = harness.tray_config_path();
    let tray_config: Value =
        serde_json::from_str(&fs::read_to_string(&tray_config_path).unwrap()).unwrap();
    let menu = tray_config["menu"].as_array().expect("菜单应为数组");
    assert_eq!(menu[0]["url"].as_str(), Some(url.as_str()));
    for (index, id) in ["ble_service", "autostart", "silent"].iter().enumerate() {
        let item = &menu[index + 1];
        assert_eq!(item["id"].as_str(), Some(*id));
        assert_eq!(item["checked"].as_bool(), Some(false), "{}", id);
    }

    let starts = harness.wait_for_starts(1, STARTUP_TIMEOUT);
    assert_eq!(starts.len(), 1);
    let host_config = PathBuf::from(&starts[0].1);
    assert_eq!(
        host_config,
        std::path::absolute(&tray_config_path).unwrap(),
        "宿主应收到生成的托盘配置路径"
    );
    let host_pid = starts[0].0;

    // 核心创建后按当前状态回写三项勾选；非静默模式不自动启动 BLE 服务
    let lines = harness.wait_for_received(1, 3, STARTUP_TIMEOUT);
    assert_eq!(
        lines,
        vec![
            update_line("ble_service", false),
            update_line("autostart", false),
            update_line("silent", false),
        ]
    );

    // 默认非静默：打开控制台地址而不是启动服务
    app.wait_for_open_url(&url, STARTUP_TIMEOUT);
    assert_eq!(harness.wait_for_received(1, 3, STARTUP_TIMEOUT).len(), 3);
    let stderr = app.stderr();
    assert!(
        !stderr.contains("正在启动服务") && !stderr.contains("BLE 启动失败"),
        "非静默启动不应尝试启动 BLE 服务: {}",
        stderr
    );

    // 内嵌 HTTP 控制台已就绪并暴露核心当前状态
    let response = http_get(port, "/api/status", &token);
    assert!(response.contains("200 OK"), "响应: {}", response);
    assert!(response.contains(r#"{"running":false}"#), "响应: {}", response);

    // 托盘点击静默开关：勾选态回写并在配置中落盘
    harness.write_control("@1 click silent false");
    let lines = harness.wait_for_received(1, 4, STARTUP_TIMEOUT);
    assert_eq!(lines[3], update_line("silent", true));
    let config_file = harness.config_file();
    poll_until(STARTUP_TIMEOUT, "静默模式落盘", || {
        fs::read_to_string(&config_file)
            .ok()
            .and_then(|content| serde_json::from_str::<Value>(&content).ok())
            .is_some_and(|value| value["silent_mode"] == Value::Bool(true))
    });

    // 点击退出：删除地址文件、通知宿主 shutdown、以 0 退出
    harness.write_control("@1 click quit");
    let status = app
        .wait_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("退出超时；stderr: {}", app.stderr()));
    assert!(status.success(), "点击退出后进程应以 0 退出: {}", status);
    assert!(!harness.url_path().exists(), "退出后应删除地址文件");
    poll_until(EXIT_TIMEOUT, "宿主收到 shutdown 并退出", || {
        stopped_marker(&harness.host_state_dir(), 1) && !process_alive(host_pid)
    });
    let lines = harness.wait_for_received(1, 5, STARTUP_TIMEOUT);
    assert_eq!(lines[4], r#"{"type":"shutdown"}"#);
    let response = TcpStream::connect_timeout(
        &format!("127.0.0.1:{}", port).parse::<SocketAddr>().unwrap(),
        Duration::from_millis(500),
    );
    assert!(response.is_err(), "退出后控制台端口应关闭");
}

#[test]
fn second_instance_opens_existing_console_and_exits_success() {
    let harness = AppHarness::new("e2e-second-instance");
    let (mut first, url) = spawn_first_ready(&harness, "first");

    let mut second = harness.spawn("second");
    let status = second
        .wait_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("第二个实例应快速退出；stderr: {}", second.stderr()));
    assert!(status.success(), "重复启动应成功退出: {}", status);
    second.wait_for_open_url(&url, STARTUP_TIMEOUT);
    assert_eq!(
        starts(&harness.host_state_dir()).len(),
        1,
        "重复启动不应再拉起托盘宿主"
    );
    assert_eq!(
        fs::read_to_string(harness.url_path()).unwrap(),
        url,
        "重复启动不应改写地址文件"
    );
    assert!(first.wait_exit(Duration::from_millis(100)).is_none(), "首个实例应继续运行");

    quit(&mut first, &harness);
    assert!(!harness.url_path().exists());
}

#[test]
fn second_instance_waits_for_url_during_first_startup_window() {
    let harness = AppHarness::new("e2e-startup-window");
    // 首个实例要等宿主延迟就绪后才写地址文件，第二个实例在启动窗口内进入等待轮询
    harness.write_control("@1 ready_after 1500");
    let mut first = harness.spawn("first");
    harness.wait_for_starts(1, STARTUP_TIMEOUT);
    assert!(!harness.url_path().exists(), "前置条件：地址文件尚未写出");

    let mut second = harness.spawn("second");
    let status = second
        .wait_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("等待地址文件后应退出；stderr: {}", second.stderr()));
    assert!(status.success(), "启动窗口内的重复启动应成功退出: {}", status);

    let url = harness.url(Duration::from_secs(1));
    second.wait_for_open_url(&url, STARTUP_TIMEOUT);
    first.wait_for_open_url(&url, STARTUP_TIMEOUT);
    assert_eq!(
        starts(&harness.host_state_dir()).len(),
        1,
        "第二个实例不应再拉起托盘宿主"
    );
    assert!(
        first.wait_exit(Duration::from_millis(100)).is_none(),
        "首个实例应继续运行"
    );

    harness.write_control("@1 click quit");
    let status = first
        .wait_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("退出超时；stderr: {}", first.stderr()));
    assert!(status.success());
}

#[test]
fn host_start_failure_exits_nonzero_without_writing_url_file() {
    let harness = AppHarness::new("e2e-host-failure");
    harness.write_control("@1 error CONFIG_ERROR true 配置已损坏");
    harness.write_control("@1 exit 3");
    let mut app = harness.spawn("host-failure");

    let status = app
        .wait_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("宿主启动失败后应退出；stderr: {}", app.stderr()));
    assert!(!status.success(), "宿主启动失败应以非零码退出: {}", status);
    let stderr = app.stderr();
    assert!(stderr.contains("启动失败"), "stderr: {}", stderr);
    assert!(
        stderr.contains("CONFIG_ERROR") && stderr.contains("配置已损坏"),
        "失败日志应包含宿主致命错误: {}",
        stderr
    );
    assert!(!harness.url_path().exists(), "启动失败不应残留地址文件");
    assert!(harness.tray_config_path().is_file(), "宿主拉起前已生成托盘资源");
}

#[test]
fn missing_host_executable_exits_nonzero_without_writing_url_file() {
    let harness = AppHarness::new("e2e-host-missing");
    // 通过环境变量指向不存在的宿主路径
    let missing_host = harness.root().join("no-such-simple-tray-host");
    let open_log = harness.root().join("open-missing.log");
    let stderr_log = harness.root().join("stderr-missing.log");
    let child = Command::new(app_binary_path())
        .env("HOME", harness.root())
        .env("APPDATA", harness.root())
        .env("BLE_NOTIFICATION_SYNC_TRAY_HOST", &missing_host)
        .env("PATH", path_with_shim_dir(&harness.shim_dir))
        .env("FAKE_OPEN_LOG", &open_log)
        .env_remove("WINEPREFIX")
        .env_remove("WINELOADER")
        .env_remove("WINEDEBUG")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(
            File::create(&stderr_log).expect("创建 stderr 文件失败"),
        ))
        .spawn()
        .expect("拉起 Web 控制台可执行文件失败");
    let mut app = AppProcess {
        child: Some(child),
        open_log,
        stderr_log,
    };
    let status = app
        .wait_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("宿主缺失时应退出；stderr: {}", app.stderr()));
    assert!(!status.success());
    let stderr = app.stderr();
    assert!(stderr.contains("启动失败"), "stderr: {}", stderr);
    assert!(
        stderr.contains("无法启动托盘宿主") && stderr.contains("no-such-simple-tray-host"),
        "失败日志应说明宿主可执行文件无法启动: {}",
        stderr
    );
    assert!(!harness.url_path().exists(), "宿主缺失不应写地址文件");
    assert!(
        !harness.host_state_dir().join("starts.log").exists(),
        "宿主未成功拉起不应有启动记录"
    );
}

#[test]
fn tray_config_write_failure_exits_nonzero_without_starting_host() {
    let harness = AppHarness::new("e2e-tray-config-failure");
    fs::create_dir_all(harness.config_dir()).unwrap();
    let tray_dir_path = harness.config_dir().join("tray");
    fs::write(&tray_dir_path, b"not a directory").unwrap();

    let mut app = harness.spawn("tray-failure");
    let status = app
        .wait_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("托盘资源写入失败后应退出；stderr: {}", app.stderr()));
    assert!(!status.success());
    let stderr = app.stderr();
    assert!(stderr.contains("启动失败"), "stderr: {}", stderr);
    assert!(
        stderr.contains("写入托盘资源失败"),
        "失败日志应说明托盘资源写入失败: {}",
        stderr
    );
    assert!(!harness.url_path().exists(), "托盘资源失败不应写地址文件");
    assert!(tray_dir_path.is_file(), "不应把未启动的托盘目录删掉");
}

#[test]
fn url_file_write_failure_cleans_up_host_and_exits_nonzero() {
    let harness = AppHarness::new("e2e-url-write-failure");
    // 地址文件路径被目录占据：写地址文件失败，此时宿主已启动，应清理后非零退出
    fs::create_dir_all(harness.url_path()).unwrap();

    let mut app = harness.spawn("url-failure");
    let status = app
        .wait_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("地址文件写入失败后应退出；stderr: {}", app.stderr()));
    assert!(!status.success());
    let stderr = app.stderr();
    assert!(stderr.contains("启动失败"), "stderr: {}", stderr);
    assert!(
        stderr.contains("写入控制台地址文件"),
        "失败日志应说明写地址文件失败: {}",
        stderr
    );
    poll_until(EXIT_TIMEOUT, "清理阶段通知宿主退出", || {
        stopped_marker(&harness.host_state_dir(), 1)
    });
    let lines = harness.wait_for_received(1, 4, STARTUP_TIMEOUT);
    assert_eq!(lines[3], r#"{"type":"shutdown"}"#);
    assert!(harness.url_path().is_dir(), "测试占位的目录不应被改写");
}

#[test]
fn host_unavailable_reconnects_resyncs_checks_and_logs_without_exiting() {
    let harness = AppHarness::new("e2e-host-reconnect");
    harness.write_control("@1 exit_after_ready 2500 2");
    let mut app = harness.spawn("reconnect");

    harness.url(STARTUP_TIMEOUT);
    let starts = harness.wait_for_starts(1, STARTUP_TIMEOUT);
    let first_pid = starts[0].0;
    harness.wait_for_received(1, 3, STARTUP_TIMEOUT);

    // 宿主错误与宿主诊断日志只记录，不退出
    harness.write_control("@1 error NONFATAL false 一次非致命错误");
    harness.write_control("@1 stderr 宿主诊断输出");
    app.wait_stderr_contains("托盘宿主错误 NONFATAL: 一次非致命错误", STARTUP_TIMEOUT);
    app.wait_stderr_contains("[tray-host] 宿主诊断输出", STARTUP_TIMEOUT);
    assert!(
        app.wait_exit(Duration::from_millis(100)).is_none(),
        "非致命宿主事件不应导致进程退出"
    );

    // 宿主退出后记录不可用并继续运行，退避重拉后回写三项勾选
    app.wait_stderr_contains("托盘宿主不可用", STARTUP_TIMEOUT);
    assert!(
        app.wait_exit(Duration::from_millis(100)).is_none(),
        "宿主不可用不应导致进程退出"
    );
    let starts = harness.wait_for_starts(2, STARTUP_TIMEOUT);
    assert_ne!(starts[1].0, first_pid);
    app.wait_stderr_contains("托盘宿主已重新就绪", STARTUP_TIMEOUT);

    // 重连时客户端先重放期望勾选（3 行），就绪后应用再同步三项（3 行）
    let lines = harness.wait_for_received(2, 6, STARTUP_TIMEOUT);
    assert_eq!(
        lines,
        vec![
            update_line("ble_service", false),
            update_line("autostart", false),
            update_line("silent", false),
            update_line("ble_service", false),
            update_line("autostart", false),
            update_line("silent", false),
        ]
    );

    // 重连后退出仍走完整清理路径
    quit(&mut app, &harness);
    assert!(!harness.url_path().exists());
    poll_until(EXIT_TIMEOUT, "重连后的宿主收到 shutdown 并退出", || {
        stopped_marker(&harness.host_state_dir(), 2)
    });
    let lines = harness.wait_for_received(2, 7, STARTUP_TIMEOUT);
    assert_eq!(lines[6], r#"{"type":"shutdown"}"#);
}
