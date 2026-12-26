//! 测试用假 simple-tray-host：按控制文件编排交互，供 `ble-notification-sync-web` 的宿主客户端测试使用。
//!
//! 与 TrayHost 的约定：
//! - 以 `--config <path>` 启动，控制文件、交互记录都放在配置文件所在目录（即各用例的隔离临时目录）
//! - `starts.log` 每次启动追加一行 `<pid>\t<config>`，行号即连接代际（从 1 开始）
//! - `received.<代际>.log` 追加收到的每一条 stdin 原文（不含结尾换行）
//! - `stopped.<代际>` 在收到 shutdown 后、进程退出前写入
//! - `control.txt` 每行一条控制命令；`@<代际> <命令>` 只对该代际生效，无前缀的命令对所有代际生效
//!
//! 控制命令（逐条在启动时先处理已有的行，随后每 5ms 追加处理新行）：
//! - `no_ready` 不自动发 ready；`ready_after <ms>` 延迟发 ready；`ready` 立即发 ready
//! - `exit <code>` 立即退出；`exit_after_ready <ms> [code]` 就绪后延时退出
//! - `no_ack` 关闭全部自动回执；`no_ack_notify` / `no_ack_update`；`no_ack_id <id>` 只关闭该 id 的回执；`ack` 恢复自动回执
//! - 以 `reg` 或浏览器启动器名称（powershell.exe/explorer.exe/xdg-open/...）复制本程序时，作为外部命令垫片运行
//! - `ack_delay_ms <ms>` 自动回执的延迟
//! - `freeze_stdin` 不读取 stdin（模拟宿主卡住）
//! - `close_stdin` 关闭 stdin 读端但进程保持运行（模拟断管，非 Windows）
//! - `error <code> <fatal> <message...>` 发送 error 消息
//! - `click <id> [true|false]` 发送 click 消息
//! - `stdout_raw <一行原文>` 原样写一行到 stdout
//! - `stderr <一行文本>` 写一行到 stderr
//! - `late_ack_child <ms> <一行原文>` 拉起一个继承 stdout 的子进程，延时后写出该行（父进程可先退出）

use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(5);

fn main() {
    // 以垫片名称（reg / 浏览器启动器）运行时扮演对应外部命令，避免测试触达真实注册表或浏览器
    if let Some(kind) = shim_kind() {
        run_shim(kind);
        return;
    }

    if let Ok(line) = env::var("FAKE_HOST_CHILD_LINE") {
        run_late_child(line);
        return;
    }

    let config = parse_config_arg();
    let state_dir = config
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let _ = fs::create_dir_all(&state_dir);

    let generation = register_start(&state_dir, &config);
    let mut control = ControlReader::new(state_dir.join("control.txt"));

    let stdin_frozen = Arc::new(AtomicBool::new(false));
    let ignore_eof = Arc::new(AtomicBool::new(false));
    let mut host = Host {
        generation,
        state_dir,
        pid: std::process::id(),
        out: io::stdout(),
        ready_emitted: false,
        no_ready: false,
        scheduled_ready: None,
        exit_after_ready: None,
        exit_deadline: None,
        exit_code: 1,
        ack_notify: true,
        ack_update: true,
        ack_delay: Duration::ZERO,
        no_ack_ids: HashSet::new(),
        pending_acks: Vec::new(),
    };

    // 先处理启动前已写好的控制行，再决定是否自动发送 ready
    let initial = control.poll();
    for (scope, command) in initial {
        if scope.is_none_or(|scope| scope == host.generation) {
            if let Some(code) = host.apply(&command, &stdin_frozen, &ignore_eof) {
                std::process::exit(code);
            }
        }
    }
    if !host.no_ready && host.scheduled_ready.is_none() && !host.ready_emitted {
        host.emit_ready();
    }

    let stdin_receiver = spawn_stdin_reader(Arc::clone(&stdin_frozen));
    let mut lines_open = true;

    loop {
        if lines_open {
            match stdin_receiver.recv_timeout(POLL) {
                Ok(line) => {
                    if let Some(code) = host.handle_stdin(&line) {
                        std::process::exit(code);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    lines_open = false;
                    if !ignore_eof.load(Ordering::Acquire) {
                        std::process::exit(0);
                    }
                }
            }
        } else {
            thread::sleep(POLL);
        }

        for (scope, command) in control.poll() {
            if scope.is_none_or(|scope| scope == host.generation) {
                if let Some(code) = host.apply(&command, &stdin_frozen, &ignore_eof) {
                    std::process::exit(code);
                }
            }
        }

        host.flush_due_work();
    }
}

fn parse_config_arg() -> PathBuf {
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--config" {
            if let Some(value) = args.next() {
                return PathBuf::from(value);
            }
        }
    }
    eprintln!("fake_tray_host: 缺少 --config 参数");
    std::process::exit(2);
}

fn register_start(state_dir: &PathBuf, config: &PathBuf) -> usize {
    let path = state_dir.join("starts.log");
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let generation = existing.lines().filter(|line| !line.is_empty()).count() + 1;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .expect("打开 starts.log 失败");
    writeln!(file, "{}\t{}", std::process::id(), config.display()).expect("写入 starts.log 失败");
    file.flush().expect("刷新 starts.log 失败");
    generation
}

fn run_late_child(line: String) {
    let delay = env::var("FAKE_HOST_CHILD_DELAY_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    thread::sleep(Duration::from_millis(delay));
    let mut out = io::stdout();
    let _ = writeln!(out, "{}", line);
    let _ = out.flush();
}

// ── 外部命令垫片：同一可执行文件按启动名称扮作 reg 与浏览器启动器 ──

#[derive(Clone, Copy)]
enum ShimKind {
    Reg,
    Launcher,
}

fn shim_kind() -> Option<ShimKind> {
    let executable = env::current_exe().ok()?;
    let stem = executable.file_stem()?.to_string_lossy().to_ascii_lowercase();
    match stem.as_str() {
        "reg" => Some(ShimKind::Reg),
        "powershell" | "explorer" | "xdg-open" | "gio" | "gnome-open" | "kde-open" | "wslview"
        | "winebrowser" => Some(ShimKind::Launcher),
        _ => None,
    }
}

fn run_shim(kind: ShimKind) {
    match kind {
        ShimKind::Reg => run_reg_shim(),
        ShimKind::Launcher => run_launcher_shim(),
    }
}

fn shim_args() -> Vec<String> {
    env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

fn append_shim_log(env_name: &str, line: &str) {
    let Some(path) = env::var_os(env_name) else {
        return;
    };
    if path.is_empty() {
        return;
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{}", line);
        let _ = file.flush();
    }
}

/// 浏览器启动器垫片：只记录调用参数与 `open` crate 传入的目标地址，不打开任何页面
fn run_launcher_shim() {
    let name = env::current_exe()
        .ok()
        .and_then(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let args = shim_args();
    let target = env::var("OPEN_RS_TARGET").unwrap_or_default();
    append_shim_log(
        "FAKE_OPEN_LOG",
        &format!("{}\t{}\t{}", name, args.join("\t"), target),
    );
    std::process::exit(0);
}

/// 注册表命令垫片：按环境变量决定查询结果与写入成败，并记录每次调用
fn run_reg_shim() {
    let args = shim_args();
    append_shim_log("FAKE_REG_LOG", &args.join(" "));
    match args.first().map(String::as_str) {
        Some("query") => {
            if env::var("FAKE_REG_QUERY").as_deref() == Ok("present") {
                let line = "    BLE Notification Sync    REG_SZ    C:\\Program Files\\BleNotificationSync\\app.exe\n";
                let _ = io::stdout().write_all(line.as_bytes());
                let _ = io::stdout().flush();
                std::process::exit(0);
            }
            std::process::exit(1);
        }
        Some("add") | Some("delete") => {
            if env::var("FAKE_REG_WRITE_FAIL").as_deref() == Ok("1") {
                std::process::exit(1);
            }
            std::process::exit(0);
        }
        _ => std::process::exit(0),
    }
}

// ── 控制文件增量读取 ──

struct ControlReader {
    path: PathBuf,
    offset: u64,
}

impl ControlReader {
    fn new(path: PathBuf) -> Self {
        Self { path, offset: 0 }
    }

    /// 读出所有完整的新行，解析出可选代际与命令文本
    fn poll(&mut self) -> Vec<(Option<usize>, String)> {
        let Ok(content) = fs::read(&self.path) else {
            return Vec::new();
        };
        if (content.len() as u64) <= self.offset {
            return Vec::new();
        }
        let start = self.offset as usize;
        let Some(last_newline) = content[start..].iter().rposition(|&b| b == b'\n') else {
            return Vec::new();
        };
        let chunk = &content[start..=start + last_newline];
        self.offset += chunk.len() as u64;
        let text = String::from_utf8_lossy(chunk);
        let mut commands = Vec::new();
        for raw in text.split('\n') {
            let line = raw.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            commands.push(parse_scoped_command(line));
        }
        commands
    }
}

fn parse_scoped_command(line: &str) -> (Option<usize>, String) {
    if let Some(rest) = line.strip_prefix('@') {
        if let Some((number, command)) = rest.split_once(' ') {
            if let Ok(number) = number.parse::<usize>() {
                return (Some(number), command.trim_end_matches('\r').to_string());
            }
        }
    }
    (None, line.to_string())
}

// ── stdin 读取线程 ──

fn spawn_stdin_reader(frozen: Arc<AtomicBool>) -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        // 一开始就冻结：完全不读取 stdin，让写入方很快写满管道
        if frozen.load(Ordering::Acquire) {
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        let mut reader = BufReader::new(io::stdin());
        let mut buffer = String::new();
        loop {
            buffer.clear();
            match reader.read_line(&mut buffer) {
                Ok(0) => break,
                Ok(_) => {
                    let line = buffer.trim_end_matches(['\r', '\n']).to_string();
                    if sender.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    receiver
}

// ── 宿主状态与命令处理 ──

struct Host {
    generation: usize,
    state_dir: PathBuf,
    pid: u32,
    out: io::Stdout,
    ready_emitted: bool,
    no_ready: bool,
    scheduled_ready: Option<Instant>,
    exit_after_ready: Option<Duration>,
    exit_deadline: Option<Instant>,
    exit_code: i32,
    ack_notify: bool,
    ack_update: bool,
    ack_delay: Duration,
    no_ack_ids: HashSet<String>,
    pending_acks: Vec<(Instant, String)>,
}

impl Host {
    fn write_line(&mut self, line: &str) {
        let mut out = self.out.lock();
        let _ = writeln!(out, "{}", line);
        let _ = out.flush();
    }

    fn emit_ready(&mut self) {
        if self.ready_emitted {
            return;
        }
        self.ready_emitted = true;
        self.write_line(&format!(
            r#"{{"type":"ready","pid":{},"protocol":2}}"#,
            self.pid
        ));
        if let Some(delay) = self.exit_after_ready.take() {
            self.exit_deadline = Some(Instant::now() + delay);
        }
    }

    fn log_received(&self, line: &str) {
        let path = self
            .state_dir
            .join(format!("received.{}.log", self.generation));
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("打开接收记录失败");
        writeln!(file, "{}", line).expect("写入接收记录失败");
        file.flush().expect("刷新接收记录失败");
    }

    fn write_stopped_marker(&self) {
        let path = self.state_dir.join(format!("stopped.{}", self.generation));
        let _ = fs::write(path, self.pid.to_string());
    }

    /// 处理一条 stdin 消息；返回 Some 退出码表示应立即退出
    fn handle_stdin(&mut self, line: &str) -> Option<i32> {
        self.log_received(line);
        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => return None,
        };
        let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "notify" | "update" => {
                let enabled = if kind == "notify" {
                    self.ack_notify
                } else {
                    self.ack_update
                };
                let id = value
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                // 按 id 关闭单条请求的回执：用于构造单项回写失败、其余项仍成功的场景
                if enabled && !self.no_ack_ids.contains(&id) {
                    let reference = if kind == "notify" { "notify" } else { "update" };
                    let ack = format!(
                        r#"{{"type":"ack","ref":"{}","id":{}}}"#,
                        reference,
                        serde_json::to_string(&id).unwrap()
                    );
                    self.pending_acks
                        .push((Instant::now() + self.ack_delay, ack));
                }
                None
            }
            "shutdown" => {
                self.write_stopped_marker();
                Some(0)
            }
            _ => None,
        }
    }

    fn flush_due_work(&mut self) {
        let now = Instant::now();
        if let Some(deadline) = self.scheduled_ready {
            if now >= deadline {
                self.scheduled_ready = None;
                self.emit_ready();
            }
        }
        let mut index = 0;
        while index < self.pending_acks.len() {
            if self.pending_acks[index].0 <= now {
                let (_, ack) = self.pending_acks.remove(index);
                self.write_line(&ack);
            } else {
                index += 1;
            }
        }
        if let Some(deadline) = self.exit_deadline {
            if now >= deadline {
                std::process::exit(self.exit_code);
            }
        }
    }

    /// 执行一条控制命令；返回 Some 退出码表示应立即退出
    fn apply(
        &mut self,
        command: &str,
        frozen: &Arc<AtomicBool>,
        ignore_eof: &Arc<AtomicBool>,
    ) -> Option<i32> {
        let (name, rest) = command
            .split_once(' ')
            .map(|(name, rest)| (name, rest))
            .unwrap_or((command, ""));
        let rest = rest.trim_start_matches(' ');
        match name {
            "no_ready" => self.no_ready = true,
            "ready_after" => {
                let ms = parse_ms(rest);
                self.no_ready = true;
                self.scheduled_ready = Some(Instant::now() + Duration::from_millis(ms));
            }
            "ready" => self.emit_ready(),
            "exit" => {
                let code = rest.trim().parse::<i32>().unwrap_or(1);
                return Some(code);
            }
            "exit_after_ready" => {
                let mut parts = rest.split_whitespace();
                let ms = parts
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                let code = parts
                    .next()
                    .and_then(|v| v.parse::<i32>().ok())
                    .unwrap_or(1);
                let delay = Duration::from_millis(ms);
                self.exit_code = code;
                if self.ready_emitted {
                    self.exit_deadline = Some(Instant::now() + delay);
                } else {
                    self.exit_after_ready = Some(delay);
                }
            }
            "no_ack" => {
                self.ack_notify = false;
                self.ack_update = false;
            }
            "no_ack_notify" => self.ack_notify = false,
            "no_ack_update" => self.ack_update = false,
            "no_ack_id" => {
                let id = rest.trim();
                if !id.is_empty() {
                    self.no_ack_ids.insert(id.to_string());
                }
            }
            "ack" => {
                self.ack_notify = true;
                self.ack_update = true;
            }
            "ack_delay_ms" => {
                self.ack_delay = Duration::from_millis(parse_ms(rest));
            }
            "freeze_stdin" => frozen.store(true, Ordering::Release),
            "close_stdin" => {
                ignore_eof.store(true, Ordering::Release);
                close_stdin();
            }
            "error" => {
                let mut parts = rest.splitn(3, ' ');
                let code = parts.next().unwrap_or("").to_string();
                let fatal = parts.next().map(|v| v == "true").unwrap_or(false);
                let message = parts.next().unwrap_or("").to_string();
                let value = serde_json::json!({
                    "type": "error",
                    "code": code,
                    "message": message,
                    "fatal": fatal,
                });
                self.write_line(&serde_json::to_string(&value).unwrap());
            }
            "click" => {
                let mut parts = rest.split_whitespace();
                let id = parts.next().unwrap_or("").to_string();
                let mut value = serde_json::json!({"type": "click", "id": id});
                if let Some(checked) = parts.next() {
                    let checked = match checked {
                        "true" => true,
                        "false" => false,
                        other => {
                            eprintln!("fake_tray_host: click checked 字段无效: {}", other);
                            return None;
                        }
                    };
                    value["checked"] = serde_json::Value::Bool(checked);
                }
                self.write_line(&serde_json::to_string(&value).unwrap());
            }
            "stdout_raw" => self.write_line(rest),
            "stderr" => {
                let mut err = io::stderr().lock();
                let _ = writeln!(err, "{}", rest);
                let _ = err.flush();
            }
            "late_ack_child" => {
                let Some((ms, line)) = rest.split_once(' ') else {
                    eprintln!("fake_tray_host: late_ack_child 缺少参数");
                    return None;
                };
                if let Ok(ms) = ms.parse::<u64>() {
                    let _ = Command::new(env::current_exe().expect("当前程序路径"))
                        .env("FAKE_HOST_CHILD_LINE", line)
                        .env("FAKE_HOST_CHILD_DELAY_MS", ms.to_string())
                        .stdin(Stdio::null())
                        .stdout(Stdio::inherit())
                        .stderr(Stdio::null())
                        .spawn();
                }
            }
            "" => {}
            other => {
                eprintln!("fake_tray_host: 未知控制命令: {}", other);
            }
        }
        None
    }
}

fn parse_ms(text: &str) -> u64 {
    text.split_whitespace()
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0)
}

#[cfg(unix)]
fn close_stdin() {
    use std::os::unix::io::FromRawFd;
    // 关闭 fd 0，写端此后写入会得到 EPIPE；进程本身继续运行
    let stdin = unsafe { std::fs::File::from_raw_fd(0) };
    drop(stdin);
}

#[cfg(not(unix))]
fn close_stdin() {
    // Windows 下不提供断管模拟，相关用例仅 Unix 运行
}
