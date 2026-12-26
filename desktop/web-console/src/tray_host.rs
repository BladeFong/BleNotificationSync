//! simple-tray-host 宿主客户端：拉起伴生进程，经 stdin/stdout 的 JSON Lines 收发消息并等待宿主就绪；
//! 宿主退出后按指数退避重拉，直到被请求退出。
//!
//! 宿主进程由后台任务独自持有，对外句柄可以克隆，所有克隆共享同一个后台任务与同一个宿主

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{broadcast, oneshot, watch, Mutex};
use tokio::task::JoinHandle;

use crate::tray_menu::TrayMenuId;
use crate::tray_protocol::{AckRef, EncodeError, HostMessage, ParentMessage};

/// 宿主事件总线容量：订阅者落后超过该条数会收到 Lagged，诊断类事件允许丢弃
const EVENT_BUS_CAPACITY: usize = 256;

/// 宿主退出后读完它剩余输出的上限：管道随进程关闭，正常瞬间读完，
/// 上限只防着管道被别的进程占着不关
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// 写入超时后连接失效的原因：宿主不再读取输入
const CONNECTION_STALLED: &str = "托盘宿主不再读取输入，已结束并等待重新拉起";
/// 写入撞上断管后连接失效的原因：宿主已经断开
const CONNECTION_BROKEN: &str = "与托盘宿主的连接已断开，等待重新拉起";
/// 写入进行中被放弃后连接失效的原因：写入没有完成，宿主的状况不明
const CONNECTION_INTERRUPTED: &str = "向托盘宿主的写入没有完成，已结束并等待重新拉起";

/// Windows：拉起宿主时不创建控制台窗口
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// 拉起宿主所需的路径与参数
#[derive(Debug, Clone)]
pub struct TrayHostLaunch {
    /// simple-tray-host 可执行文件，按文件路径使用，原样交给系统解析
    pub host_path: PathBuf,
    /// 托盘配置文件，即 `tray_config::write` 的返回值；启动时转成绝对路径传给宿主
    pub config_path: PathBuf,
    /// 传给宿主的 `--aumid`：仅 Windows 上已注册 AppUserModelID 时设置，宿主据此启用 WinRT Toast；
    /// 未设置或宿主 WinRT 调用失败时回退经典托盘气泡
    pub aumid: Option<String>,
}

/// 宿主客户端的时序参数，默认值即既定行为
#[derive(Debug, Clone)]
pub struct TrayHostTiming {
    /// 首次启动与每次重拉时等待宿主就绪的上限
    pub ready_timeout: Duration,
    /// 一条请求从写入宿主到收到回执的上限，写入与等待回执各算一次
    pub request_timeout: Duration,
    /// 宿主退出后的重拉间隔序列，逐级增长，末项为封顶间隔
    pub reconnect_backoff: Vec<Duration>,
    /// 宿主就绪后持续运行达到该时长，之后的退出才算新的故障周期，退避序列从头开始；
    /// 就绪后不足该时长就退出的，继续沿序列递增，避免宿主“一就绪就崩溃”时永远以最短间隔重拉
    pub backoff_reset_after: Duration,
    /// 请求退出后等待宿主自行结束的上限，超时则强制结束
    pub shutdown_grace: Duration,
}

impl Default for TrayHostTiming {
    fn default() -> Self {
        Self {
            ready_timeout: Duration::from_secs(15),
            request_timeout: Duration::from_secs(5),
            reconnect_backoff: Vec::from([
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(16),
                Duration::from_secs(30),
            ]),
            backoff_reset_after: Duration::from_secs(30),
            shutdown_grace: Duration::from_secs(2),
        }
    }
}

/// 一条经宿主弹出的系统通知
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayNotification {
    /// 标题与正文都不能是空白：宿主拒绝空标题或空正文的通知
    pub title: String,
    pub body: String,
    /// 通知大图标的 PNG 文件绝对路径；为 None 时用系统默认图标
    pub icon: Option<PathBuf>,
    /// Windows WinRT Toast 在操作中心的停留时长（毫秒）；None 用系统默认。宿主在其他通知路径忽略
    pub expire_after: Option<u32>,
}

/// 宿主对外汇报的事件
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrayHostEvent {
    /// 宿主已就绪，此后的请求才会被受理。
    /// 只上报每次重拉成功后的就绪；首次就绪早于调用方的订阅，由 `TrayHost::start` 返回成功来表达
    Ready { pid: u32, protocol: u32 },
    /// 托盘菜单项被点击；复选项附带点击后的最新勾选态，普通动作项没有勾选态
    MenuClick {
        id: TrayMenuId,
        checked: Option<bool>,
    },
    /// 宿主不可用：已退出并进入退避重拉、因不再读取输入而被结束，或一次重拉失败。
    /// 重拉成功后以 Ready 结束这一状态；首次启动失败不走事件，而是由 `TrayHost::start` 返回错误
    Unavailable { reason: String },
    /// 宿主上报的错误；fatal 为真表示宿主即将退出，随后必有 Unavailable
    HostError {
        code: String,
        message: String,
        fatal: bool,
    },
    /// 宿主侧的诊断信息：宿主 stderr 的一行，或客户端对无法识别的宿主消息的说明
    HostLog(String),
}

/// 宿主客户端出错
#[derive(Debug)]
pub enum TrayHostError {
    /// 托盘宿主可执行文件无法启动
    Spawn {
        host_path: PathBuf,
        source: io::Error,
    },
    /// 无法确定托盘配置文件的绝对路径
    ConfigPath(io::Error),
    /// 时序参数不成立
    InvalidTiming(&'static str),
    /// 宿主在就绪前退出或就绪前出错，reason 说明经过
    ExitedBeforeReady { reason: String },
    /// 等待宿主就绪超时
    ReadyTimeout { timeout: Duration },
    /// 后台任务没有给出首次启动结果就结束了
    SupervisorExited,
    /// 宿主当前不可用：尚未就绪、正在重连或已经停止，期间请求立即失败、不积压
    Unavailable(String),
    /// 通知的标题或正文是空白，宿主会拒绝
    BlankText,
    /// 目标菜单项不是复选项，没有勾选态
    NotCheckable(TrayMenuId),
    /// 序列化消息失败
    Encode(serde_json::Error),
    /// 消息超过宿主的单条上限，发出去也会被宿主丢弃
    MessageTooLarge { bytes: usize },
    /// 写入宿主失败或超时。写入被中断时管道里可能已经留了半行，这条连接随即被收回，等待重新拉起
    Write(io::Error),
    /// 宿主没有在限定时间内回执
    AckTimeout,
}

impl fmt::Display for TrayHostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn { host_path, source } => {
                write!(f, "无法启动托盘宿主 {}: {}", host_path.display(), source)
            }
            Self::ConfigPath(source) => {
                write!(f, "无法确定托盘配置文件的绝对路径: {}", source)
            }
            Self::InvalidTiming(reason) => write!(f, "宿主时序参数无效: {}", reason),
            Self::ExitedBeforeReady { reason } => write!(f, "托盘宿主未能就绪: {}", reason),
            Self::ReadyTimeout { timeout } => {
                write!(f, "托盘宿主未在 {:?} 内就绪", timeout)
            }
            Self::SupervisorExited => f.write_str("宿主后台任务已结束"),
            Self::Unavailable(reason) => f.write_str(reason),
            Self::BlankText => f.write_str("通知的标题与正文不能是空白"),
            Self::NotCheckable(id) => write!(f, "菜单项 {} 不是复选项，没有勾选态", id.as_str()),
            Self::Encode(error) => write!(f, "序列化宿主消息失败: {}", error),
            Self::MessageTooLarge { bytes } => write!(
                f,
                "消息 {} 字节，超过宿主单条上限 {} 字节",
                bytes,
                crate::tray_protocol::MAX_LINE_BYTES
            ),
            Self::Write(error) => write!(f, "写入托盘宿主失败，连接已收回: {}", error),
            Self::AckTimeout => f.write_str("托盘宿主未在限定时间内回执"),
        }
    }
}

impl std::error::Error for TrayHostError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn { source, .. } | Self::ConfigPath(source) | Self::Write(source) => {
                Some(source)
            }
            Self::Encode(error) => Some(error),
            _ => None,
        }
    }
}

/// 跨线程共享的宿主客户端句柄
#[derive(Clone)]
pub struct TrayHost {
    lease: HandleLease,
}

/// 句柄的存活凭据：随句柄克隆与释放增减计数，最后一个句柄被释放时由后台任务收尾
struct HandleLease(Arc<Shared>);

impl Clone for HandleLease {
    fn clone(&self) -> Self {
        self.0.handles.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(&self.0))
    }
}

impl Drop for HandleLease {
    fn drop(&mut self) {
        // 此后不会再有人请求退出：宿主不能在没人使用时被继续维持
        if self.0.handles.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.request_stop();
        }
    }
}

/// 后台任务与全部句柄共享的状态
struct Shared {
    launch: TrayHostLaunch,
    timing: TrayHostTiming,
    /// 存活句柄数，由 HandleLease 维护
    handles: AtomicUsize,
    /// 生命周期：承载“请求停止”与“已停止”两个方向的通知
    state: watch::Sender<Lifecycle>,
    events: broadcast::Sender<TrayHostEvent>,
    /// 当前宿主的 stdin 写半部；为 None 表示宿主不可用
    stdin: Mutex<Option<ChildStdin>>,
    /// 宿主当前是否就绪
    ready: AtomicBool,
    /// 已发出、等待回执的请求：请求标识到它的等待方。
    /// 通知用客户端分配的序号作标识，菜单更新用菜单项标识作标识（宿主回执时原样回传）
    pending: StdMutex<HashMap<String, oneshot::Sender<Result<(), TrayHostError>>>>,
    /// 串行化在途的菜单勾选态回写
    check_writes: Mutex<()>,
    /// 请求标识的序号，进程内唯一
    request_seq: AtomicU64,
    /// 连接代际：每拉起一次宿主递增。菜单更新的回执以菜单项标识关联，
    /// 上一个宿主残留在管道里的回执不能命中新连接上的请求，按代际区分
    generation: AtomicU64,
    /// 连接失效的原因：请求方写入被中断时记下，后台任务读到后结束当前宿主并重拉；
    /// 新连接就绪时清空
    connection_lost: watch::Sender<Option<String>>,
    /// 回写过的菜单勾选态：宿主每次就绪后重放，重连后菜单才与程序状态一致。
    /// 按菜单项排序，重放顺序确定
    desired_checks: StdMutex<BTreeMap<TrayMenuId, bool>>,
}

/// 客户端生命周期
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lifecycle {
    /// 后台任务运行中
    Running,
    /// 已请求停止，后台任务正在收尾
    Stopping,
    /// 后台任务已结束，宿主进程已不在
    Stopped,
}

/// 宿主就绪消息的内容
#[derive(Debug, Clone, Copy)]
struct ReadyInfo {
    pid: u32,
    protocol: u32,
}

impl TrayHost {
    /// 以默认时序拉起宿主，等到宿主就绪后返回。
    ///
    /// 首次拉起失败、宿主在就绪前退出或就绪超时都视为致命情况：不重试，错误交给调用方据以退出。
    /// 此后宿主异常退出由后台任务自动重拉，不再经这里报告
    pub async fn start(launch: TrayHostLaunch) -> Result<Self, TrayHostError> {
        Self::start_with_timing(launch, TrayHostTiming::default()).await
    }

    /// 同 `start`，时序参数由调用方给定
    pub async fn start_with_timing(
        mut launch: TrayHostLaunch,
        timing: TrayHostTiming,
    ) -> Result<Self, TrayHostError> {
        if timing.reconnect_backoff.is_empty() {
            return Err(TrayHostError::InvalidTiming("重拉间隔序列不能为空"));
        }
        // 宿主按自己的工作目录解析相对路径，配置文件的位置不能随工作目录变化
        launch.config_path =
            std::path::absolute(&launch.config_path).map_err(TrayHostError::ConfigPath)?;

        let (state, _) = watch::channel(Lifecycle::Running);
        let (connection_lost, _) = watch::channel(None);
        let (events, _) = broadcast::channel(EVENT_BUS_CAPACITY);
        let shared = Arc::new(Shared {
            launch,
            timing,
            handles: AtomicUsize::new(1),
            state,
            events,
            stdin: Mutex::new(None),
            ready: AtomicBool::new(false),
            pending: StdMutex::new(HashMap::new()),
            check_writes: Mutex::new(()),
            request_seq: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            connection_lost,
            desired_checks: StdMutex::new(BTreeMap::new()),
        });

        let (first_tx, first_rx) = oneshot::channel();
        tokio::spawn(supervise(Arc::clone(&shared), first_tx));
        match first_rx.await {
            Ok(result) => result.map(|()| Self {
                lease: HandleLease(shared),
            }),
            Err(_) => Err(TrayHostError::SupervisorExited),
        }
    }

    /// 订阅宿主事件；没有订阅者时事件直接丢弃，不补发
    pub fn subscribe(&self) -> broadcast::Receiver<TrayHostEvent> {
        self.shared().events.subscribe()
    }

    /// 宿主当前是否就绪
    pub fn is_ready(&self) -> bool {
        self.shared().ready.load(Ordering::Acquire)
    }

    /// 发送一条系统通知，返回成功表示宿主已受理并处理了这条通知。
    /// 宿主在底层通知派发失败时只在自己的 stderr 记一条警告、照常回执，
    /// 这类失败以 `TrayHostEvent::HostLog` 到达；宿主不可用期间请求立即失败，不积压到恢复后再弹出
    pub async fn notify(&self, notification: TrayNotification) -> Result<(), TrayHostError> {
        if notification.title.trim().is_empty() || notification.body.trim().is_empty() {
            return Err(TrayHostError::BlankText);
        }
        let TrayNotification {
            title,
            body,
            icon,
            expire_after,
        } = notification;
        let shared = self.shared();
        shared
            .request(&ParentMessage::Notify {
                id: shared.allocate_request_id("notify"),
                title,
                body,
                icon: icon.map(|path| path.to_string_lossy().into_owned()),
                expire_after,
            })
            .await
    }

    /// 回写复选项的勾选态。
    /// 无论本次是否回写成功，传入的值都记为期望状态：宿主重连就绪后由客户端自动重放
    pub async fn set_checked(&self, id: TrayMenuId, checked: bool) -> Result<(), TrayHostError> {
        if !id.is_checkable() {
            return Err(TrayHostError::NotCheckable(id));
        }
        self.shared()
            .desired_checks
            .lock()
            .unwrap()
            .insert(id, checked);
        self.shared().update_checked(id, checked).await
    }

    /// 请求宿主退出并等待它结束，此后所有克隆上的请求都失败。可以重复调用
    pub async fn shutdown(&self) {
        let shared = self.shared();
        let _ = shared.stop().await;
    }

    fn shared(&self) -> &Shared {
        &self.lease.0
    }
}

impl Shared {
    fn allocate_request_id(&self, kind: &str) -> String {
        let seq = self.request_seq.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{}-{}", kind, seq)
    }

    /// 宿主是否已经被请求停止
    fn is_stop_requested(&self) -> bool {
        *self.state.borrow() != Lifecycle::Running
    }

    fn request_stop(&self) {
        self.state.send_if_modified(|state| {
            if *state == Lifecycle::Running {
                *state = Lifecycle::Stopping;
                true
            } else {
                false
            }
        });
    }

    /// 请求停止并等到后台任务收尾完毕
    async fn stop(&self) {
        self.request_stop();
        // wait_for 先核对当前值再等待变化：后台任务已经结束时立即返回
        let _ = self
            .state
            .subscribe()
            .wait_for(|state| *state == Lifecycle::Stopped)
            .await;
    }

    /// 等到被请求停止
    async fn wait_for_stop(&self) {
        let _ = self
            .state
            .subscribe()
            .wait_for(|state| *state != Lifecycle::Running)
            .await;
    }

    fn emit(&self, event: TrayHostEvent) {
        let _ = self.events.send(event);
    }

    /// 记下新的宿主连接，此后请求才会被受理
    async fn install_connection(&self, stdin: ChildStdin) {
        *self.stdin.lock().await = Some(stdin);
        // 新连接从干净的状态开始：上一个连接的失效通知不能落到它头上
        self.connection_lost.send_replace(None);
        self.ready.store(true, Ordering::Release);
    }

    /// 收回当前连接并了结所有等待回执的请求
    async fn remove_connection(&self) {
        self.ready.store(false, Ordering::Release);
        // 先关闭管道再了结等待方：此后到来的请求看到管道已关闭会直接失败，不会再登记进等待表
        self.stdin.lock().await.take();
        for (_, waiter) in self.pending.lock().unwrap().drain() {
            let _ = waiter.send(Err(self.unavailable()));
        }
    }

    /// 连接已不可信：收回它，并请后台任务结束当前宿主、退避后重拉。
    /// 先收回再通知：后台任务收到通知时，新来的请求已经会直接失败
    async fn lose_connection(&self, reason: &str) {
        self.remove_connection().await;
        self.mark_lost(reason);
    }

    /// 标记连接失效：此后的请求立即失败，后台任务看到标记后结束当前宿主并重拉。
    /// 只做同步的部分，收回连接的收尾由后台任务完成；不能等待的场合（写入守卫）走这里
    fn mark_lost(&self, reason: &str) {
        self.ready.store(false, Ordering::Release);
        self.connection_lost.send_replace(Some(reason.to_string()));
    }

    /// 等到当前连接被判定失效，返回原因
    async fn wait_for_connection_lost(&self) -> String {
        let mut receiver = self.connection_lost.subscribe();
        let lost = receiver.wait_for(Option::is_some).await.ok();
        // 借用不能带出这段语句，原因在这里复制出来
        lost.and_then(|lost| (*lost).clone())
            .unwrap_or_else(|| CONNECTION_STALLED.to_string())
    }

    /// 当前连接是否已经被判定失效；是则返回原因
    fn lost_reason(&self) -> Option<String> {
        (*self.connection_lost.borrow()).clone()
    }

    /// 向当前宿主写入退出请求
    async fn send_shutdown(&self) {
        let mut stdin = self.stdin.lock().await;
        if let Some(stdin) = stdin.as_mut() {
            let _ = self.write_line(stdin, &shutdown_line()).await;
        }
    }

    fn unavailable(&self) -> TrayHostError {
        let reason = if self.is_stop_requested() {
            "托盘宿主已停止"
        } else {
            "托盘宿主尚未就绪，正在等待重新拉起"
        };
        TrayHostError::Unavailable(reason.to_string())
    }

    /// 发出一条需要回执的请求：登记等待方、写入宿主，等到回执才返回成功
    async fn request(&self, message: &ParentMessage) -> Result<(), TrayHostError> {
        // 宿主不可用时直接失败，不排队等它恢复
        if !self.ready.load(Ordering::Acquire) {
            return Err(self.unavailable());
        }
        let id = message
            .request_id()
            .expect("只有通知与菜单更新走请求回执流程")
            .to_string();
        let line = message.encode_line().map_err(|error| match error {
            EncodeError::Json(error) => TrayHostError::Encode(error),
            EncodeError::TooLarge(bytes) => TrayHostError::MessageTooLarge { bytes },
        })?;
        let (sender, receipt) = oneshot::channel();
        // 登记与写入都在锁内完成；写入失败后的收尾要再拿这把锁，所以结果带到锁外处理
        let written = {
            let mut stdin = self.stdin.lock().await;
            let Some(stdin) = stdin.as_mut() else {
                return Err(self.unavailable());
            };
            self.pending.lock().unwrap().insert(id.clone(), sender);
            // 写入一旦开始就不能半途而弃：调用方在写入期间放弃这个请求时，由守卫标记连接失效
            let mut write = InterruptedWrite::armed(self);
            let result = self.write_line(stdin, &line).await;
            write.completed();
            result
        };
        if let Err(error) = written {
            // 写入被中断时可能已经有半行进了管道，这条连接不能再按行切分消息：
            // 收回它，由后台任务结束当前宿主并重拉
            self.pending.lock().unwrap().remove(&id);
            self.lose_connection(lost_reason_for(&error)).await;
            return Err(TrayHostError::Write(error));
        }
        match tokio::time::timeout(self.timing.request_timeout, receipt).await {
            Ok(Ok(result)) => result,
            // 连接被收回时等待方都会收到结果；走到这里说明宿主没有回执
            Ok(Err(_)) | Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(TrayHostError::AckTimeout)
            }
        }
    }

    /// 写入一行，带超时：宿主停止读取 stdin 时不让调用方无限等待
    async fn write_line(&self, stdin: &mut ChildStdin, line: &str) -> io::Result<()> {
        match tokio::time::timeout(
            self.timing.request_timeout,
            stdin.write_all(line.as_bytes()),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "写入宿主超时")),
        }
    }

    /// 回写勾选态。菜单更新的回执以菜单项标识关联（见 tray_protocol），同一时刻每个菜单项
    /// 只能有一个在途的回写，否则回执对不上各自的等待方：在途回写在这里串行
    async fn update_checked(&self, id: TrayMenuId, checked: bool) -> Result<(), TrayHostError> {
        let _serialized = self.check_writes.lock().await;
        self.request(&update_message(id, checked)).await
    }

    /// 宿主回执到达：唤醒对应的等待方。只认当前连接的回执，上一个宿主的迟到回执直接忽略
    fn complete_request(&self, reference: AckRef, id: &str, generation: u64) {
        if reference == AckRef::SetLocale || self.generation.load(Ordering::Acquire) != generation {
            return;
        }
        if let Some(waiter) = self.pending.lock().unwrap().remove(id) {
            let _ = waiter.send(Ok(()));
        }
    }
}

/// 退出请求的一行。消息没有可变内容，序列化不会失败
fn shutdown_line() -> String {
    ParentMessage::Shutdown
        .encode_line()
        .expect("退出消息序列化不会失败")
}

/// 一条菜单勾选态回写消息
fn update_message(id: TrayMenuId, checked: bool) -> ParentMessage {
    ParentMessage::Update {
        id: id.as_str().to_string(),
        checked,
    }
}

/// 写入过程的守卫：写入开始后、完成前被放弃时（调用方取消了请求），已经写进管道的半行
/// 同样会粘住后面的消息，与写入超时是同一回事。这里不能等待，只标记失效，
/// 结束宿主与收回连接由后台任务完成
struct InterruptedWrite<'a> {
    shared: Option<&'a Shared>,
}

impl<'a> InterruptedWrite<'a> {
    fn armed(shared: &'a Shared) -> Self {
        Self {
            shared: Some(shared),
        }
    }

    /// 写入已经有了结果，离开作用域时不再当作被放弃
    fn completed(&mut self) {
        self.shared = None;
    }
}

impl Drop for InterruptedWrite<'_> {
    fn drop(&mut self) {
        if let Some(shared) = self.shared {
            shared.mark_lost(CONNECTION_INTERRUPTED);
        }
    }
}

/// 写入失败后连接失效的原因：按失败方式区分，宿主已经断开时不写成“不再读取输入”
fn lost_reason_for(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::NotConnected
        | io::ErrorKind::UnexpectedEof => CONNECTION_BROKEN,
        _ => CONNECTION_STALLED,
    }
}

// ── 后台任务：维持宿主可用 ──

/// 后台任务的收尾守卫：任务从任何路径结束（包括 panic 展开）都把生命周期落到“已停止”，
/// 不让 shutdown 的等待方一直挂着
struct MarkStopped(Arc<Shared>);

impl Drop for MarkStopped {
    fn drop(&mut self) {
        self.0.state.send_replace(Lifecycle::Stopped);
    }
}

/// 一次拉起的结果
enum Launch {
    /// 宿主已就绪，进入运行阶段
    Ready(Box<HostRun>),
    /// 本次拉起失败，宿主进程已清理，error 说明经过
    Failed(TrayHostError),
    /// 等待就绪期间被请求停止，宿主进程已清理
    Stopped,
}

/// 运行阶段的结束方式
enum Outcome {
    /// 被请求停止，宿主已结束
    Stopped,
    /// 当前宿主不再可用、已被结束，携带原因；后台任务随后重拉
    Exited(String),
}

/// 拉起宿主、等待就绪、在宿主退出后退避重拉，直到被请求停止。
/// 首次启动的结果经 `first` 交给 `TrayHost::start`，首次失败即结束、不重试
async fn supervise(shared: Arc<Shared>, first: oneshot::Sender<Result<(), TrayHostError>>) {
    let _mark_stopped = MarkStopped(Arc::clone(&shared));
    let mut first = Some(first);
    let mut backoff = Backoff::new(&shared.timing.reconnect_backoff);

    loop {
        match launch(&shared).await {
            Launch::Ready(mut run) => {
                shared.install_connection(run.take_stdin()).await;
                let is_first = first.is_some();
                // start 的调用方已经放弃等待：没有人会使用这个宿主，直接收尾
                if first
                    .take()
                    .is_some_and(|first| first.send(Ok(())).is_err())
                {
                    run.shutdown(&shared).await;
                    shared.remove_connection().await;
                    return;
                }
                // 首次就绪由 start 返回成功来表达：它早于调用方的订阅，不作为事件发出
                let ready_at = Instant::now();
                let outcome = run.serve(&shared, !is_first).await;
                shared.remove_connection().await;
                match outcome {
                    Outcome::Stopped => return,
                    Outcome::Exited(reason) => {
                        // 稳定运行了一段时间之后才退出：这是新的故障周期，退避从头开始。
                        // 就绪后很快又退出的不算“重拉成功”，继续沿序列退避
                        if ready_at.elapsed() >= shared.timing.backoff_reset_after {
                            backoff.reset();
                        }
                        shared.emit(TrayHostEvent::Unavailable { reason })
                    }
                }
            }
            Launch::Failed(error) => {
                // 首次拉起失败是致命情况：交给 start 的调用方据以退出
                if let Some(first) = first.take() {
                    let _ = first.send(Err(error));
                    return;
                }
                shared.emit(TrayHostEvent::Unavailable {
                    reason: error.to_string(),
                });
            }
            Launch::Stopped => return,
        }
        if !backoff.wait(&shared).await {
            return;
        }
    }
}

/// 拉起宿主并等待它就绪
async fn launch(shared: &Arc<Shared>) -> Launch {
    let child = match spawn_host(shared) {
        Ok(child) => child,
        Err(source) => {
            return Launch::Failed(TrayHostError::Spawn {
                host_path: shared.launch.host_path.clone(),
                source,
            })
        }
    };
    let mut run = HostRun::start(child, shared);
    let ready_timeout = tokio::time::sleep(shared.timing.ready_timeout);
    tokio::pin!(ready_timeout);

    tokio::select! {
        biased;
        _ = shared.wait_for_stop() => {
            run.shutdown(shared).await;
            Launch::Stopped
        }
        status = run.child.wait() => {
            // 宿主已经退出：先读完它剩下的输出再组装原因，退出前最后那条致命错误才不会漏掉
            run.drain_output().await;
            let failure = TrayHostError::ExitedBeforeReady {
                reason: exit_reason(status, &run.last_fatal),
            };
            run.kill().await;
            Launch::Failed(failure)
        }
        _ = &mut ready_timeout => {
            run.kill().await;
            Launch::Failed(TrayHostError::ReadyTimeout {
                timeout: shared.timing.ready_timeout,
            })
        }
        // stdout 先于 ready 关闭时宿主正在退出：不再等它，由 wait 分支给出退出状态
        ready = wait_for_ready(&mut run.ready_rx) => {
            run.ready = Some(ready);
            Launch::Ready(Box::new(run))
        }
    }
}

/// 等待就绪消息；管道在就绪前关闭时改为永远等待，由其它分支决定结果
async fn wait_for_ready(receiver: &mut oneshot::Receiver<ReadyInfo>) -> ReadyInfo {
    match receiver.await {
        Ok(ready) => ready,
        Err(_) => std::future::pending().await,
    }
}

fn spawn_host(shared: &Shared) -> io::Result<Child> {
    let mut command = tokio::process::Command::new(&shared.launch.host_path);
    command.arg("--config").arg(&shared.launch.config_path);
    if let Some(aumid) = &shared.launch.aumid {
        command.arg("--aumid").arg(aumid);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(target_os = "windows")]
    {
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.spawn()
}

/// 一次宿主进程运行期内持有的资源
struct HostRun {
    /// 宿主进程；后台任务结束时若它还在，随之被强制结束
    child: Child,
    /// 就绪前的 stdin 写半部，就绪后交给共享状态，由请求方直接写入
    stdin: Option<ChildStdin>,
    ready_rx: oneshot::Receiver<ReadyInfo>,
    ready: Option<ReadyInfo>,
    stdout_pump: JoinHandle<()>,
    stderr_pump: JoinHandle<()>,
    /// 宿主最后一次上报的致命错误，用来说明退出原因
    last_fatal: Arc<StdMutex<Option<String>>>,
}

impl HostRun {
    /// 接管子进程的三路管道并开始读取宿主输出
    fn start(mut child: Child, shared: &Arc<Shared>) -> Self {
        // 每拉起一次就是一个新的连接代际
        let generation = shared.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let stdin = child.stdin.take().expect("宿主 stdin 已设为管道");
        let stdout = child.stdout.take().expect("宿主 stdout 已设为管道");
        let stderr = child.stderr.take().expect("宿主 stderr 已设为管道");
        let last_fatal = Arc::new(StdMutex::new(None));
        let (ready_tx, ready_rx) = oneshot::channel();

        let mut ready_tx = Some(ready_tx);
        let stdout_shared = Arc::clone(shared);
        let stdout_fatal = Arc::clone(&last_fatal);
        let stdout_pump = tokio::spawn(pump_lines(stdout, stdout_shared, move |line, state| {
            handle_host_line(line, state, generation, &mut ready_tx, &stdout_fatal);
        }));

        let stderr_pump = tokio::spawn(pump_lines(stderr, Arc::clone(shared), |line, state| {
            state.emit(TrayHostEvent::HostLog(line.to_string()));
        }));

        Self {
            child,
            stdin: Some(stdin),
            ready_rx,
            ready: None,
            stdout_pump,
            stderr_pump,
            last_fatal,
        }
    }

    fn take_stdin(&mut self) -> ChildStdin {
        self.stdin
            .take()
            .expect("就绪之前 stdin 写半部一直留在这里")
    }

    fn ready_info(&self) -> ReadyInfo {
        self.ready.expect("进入运行阶段之前宿主已经就绪")
    }

    /// 运行阶段：恢复勾选态、宣布就绪，然后等到宿主退出或被请求停止。
    /// 首个连接不发 Ready 事件：它的就绪早于调用方的订阅，由 `TrayHost::start` 的返回值表达
    async fn serve(&mut self, shared: &Shared, announce_ready: bool) -> Outcome {
        // 先恢复勾选态再宣布就绪：调用方收到 Ready 时，菜单已经与程序状态一致
        let restoring = restore_checks(shared);
        tokio::pin!(restoring);
        tokio::select! {
            biased;
            _ = shared.wait_for_stop() => return self.shutdown(shared).await,
            status = self.child.wait() => return self.exited(status).await,
            reason = shared.wait_for_connection_lost() => return self.abandon(reason).await,
            _ = &mut restoring => {}
        }
        // 重放期间连接可能已经失效：失效是在重放的写入里标下的，同一轮轮询先轮到重放分支，
        // 要到下一个等待点才会看到。宣布就绪前先核对，免得刚报就绪就报不可用
        if let Some(reason) = shared.lost_reason() {
            return self.abandon(reason).await;
        }
        if announce_ready {
            let ready = self.ready_info();
            shared.emit(TrayHostEvent::Ready {
                pid: ready.pid,
                protocol: ready.protocol,
            });
        }
        tokio::select! {
            biased;
            _ = shared.wait_for_stop() => self.shutdown(shared).await,
            status = self.child.wait() => self.exited(status).await,
            reason = shared.wait_for_connection_lost() => self.abandon(reason).await,
        }
    }

    /// 宿主自己退出：读完它剩下的输出再给出原因，退出前最后那条致命错误才不会漏掉
    async fn exited(&mut self, status: io::Result<ExitStatus>) -> Outcome {
        self.drain_output().await;
        Outcome::Exited(exit_reason(status, &self.last_fatal))
    }

    /// 连接已不可信：结束当前宿主，交给后台任务重拉
    async fn abandon(&mut self, reason: String) -> Outcome {
        self.kill().await;
        Outcome::Exited(reason)
    }

    /// 宿主退出后读完它在 stdout 上的剩余输出：退出前最后那条消息（通常是致命错误）由此才会被处理。
    /// stderr 不在这里等：它自然读到管道关闭，退出前的诊断输出照常转出去
    async fn drain_output(&mut self) {
        let _ = tokio::time::timeout(OUTPUT_DRAIN_TIMEOUT, &mut self.stdout_pump).await;
    }

    /// 请求宿主退出并等它结束：宽限期内没有退出就强制结束
    async fn shutdown(&mut self, shared: &Shared) -> Outcome {
        // 宿主收到 shutdown 或读到 stdin 结束都会注销托盘并退出，这里两条都做
        if let Some(stdin) = self.stdin.as_mut() {
            let _ = shared.write_line(stdin, &shutdown_line()).await;
        } else {
            shared.send_shutdown().await;
        }
        self.stdin.take();
        if tokio::time::timeout(shared.timing.shutdown_grace, self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
        self.stop_pumps();
        Outcome::Stopped
    }

    /// 强制结束宿主
    async fn kill(&mut self) {
        // 关闭管道后宿主也会自行退出，强制结束只为兜底
        self.stdin.take();
        let _ = self.child.kill().await;
        self.stop_pumps();
    }

    fn stop_pumps(&self) {
        self.stdout_pump.abort();
        self.stderr_pump.abort();
    }
}

/// 宿主每次就绪都按配置里的初始值渲染菜单：把回写过的勾选态重放一遍，菜单才与程序状态一致。
/// 全程持有回写锁：重放期间调用方的回写在锁外排队，不会被重放用旧值盖回去。
/// 每一项都现读期望值：排在前面各项等回执期间发生的变化，也按最新值重放
async fn restore_checks(shared: &Shared) {
    let _serialized = shared.check_writes.lock().await;
    let ids: Vec<TrayMenuId> = shared
        .desired_checks
        .lock()
        .unwrap()
        .keys()
        .copied()
        .collect();
    for id in ids {
        let Some(checked) = shared.desired_checks.lock().unwrap().get(&id).copied() else {
            continue;
        };
        let _ = shared.request(&update_message(id, checked)).await;
    }
}

/// 退出原因：退出状态，加上宿主退出前最后一次上报的致命错误
fn exit_reason(status: io::Result<ExitStatus>, last_fatal: &StdMutex<Option<String>>) -> String {
    let mut reason = match status {
        Ok(status) => format!("托盘宿主已退出（{}）", status),
        Err(error) => format!("无法获取托盘宿主的退出状态: {}", error),
    };
    if let Some(detail) = last_fatal.lock().unwrap().as_ref() {
        reason.push('：');
        reason.push_str(detail);
    }
    reason
}

/// 逐行读取宿主的一路输出直到管道关闭，每一行交给 handle；读取失败时记一条宿主日志后结束
async fn pump_lines<R: AsyncRead + Unpin>(
    reader: R,
    shared: Arc<Shared>,
    mut handle: impl FnMut(&str, &Shared),
) {
    let mut reader = BufReader::new(reader);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer).await {
            // 管道关闭：宿主已经退出
            Ok(0) => return,
            Ok(_) => {}
            Err(error) => {
                shared.emit(TrayHostEvent::HostLog(format!(
                    "读取宿主输出失败: {}",
                    error
                )));
                return;
            }
        }
        let line = String::from_utf8_lossy(&buffer);
        let line = line.trim_end_matches(['\r', '\n']);
        if !line.is_empty() {
            handle(line, &shared);
        }
    }
}

fn handle_host_line(
    line: &str,
    shared: &Shared,
    generation: u64,
    ready: &mut Option<oneshot::Sender<ReadyInfo>>,
    last_fatal: &StdMutex<Option<String>>,
) {
    match HostMessage::decode_line(line) {
        Ok(HostMessage::Ready { pid, protocol }) => {
            if let Some(ready) = ready.take() {
                let _ = ready.send(ReadyInfo { pid, protocol });
            }
        }
        Ok(HostMessage::Click { id, checked }) => match TrayMenuId::from_str(&id) {
            Ok(id) => shared.emit(TrayHostEvent::MenuClick { id, checked }),
            Err(()) => shared.emit(TrayHostEvent::HostLog(format!(
                "忽略未登记的托盘菜单点击: {}",
                id
            ))),
        },
        Ok(HostMessage::Ack { reference, id }) => {
            shared.complete_request(reference, &id, generation);
        }
        Ok(HostMessage::Error {
            code,
            message,
            fatal,
        }) => {
            if fatal {
                *last_fatal.lock().unwrap() = Some(format!("{}: {}", code, message));
            }
            shared.emit(TrayHostEvent::HostError {
                code,
                message,
                fatal,
            });
        }
        Err(error) => shared.emit(TrayHostEvent::HostLog(format!(
            "无法识别宿主消息: {}（{}）",
            error, line
        ))),
    }
}

/// 重拉退避：逐级取序列中的间隔，取到末项后不再增长；宿主稳定运行后再次退出时重置
struct Backoff<'a> {
    steps: &'a [Duration],
    attempt: usize,
}

impl<'a> Backoff<'a> {
    fn new(steps: &'a [Duration]) -> Self {
        Self { steps, attempt: 0 }
    }

    fn reset(&mut self) {
        self.attempt = 0;
    }

    /// 等待下一次重拉；返回 false 表示等待期间被请求停止
    async fn wait(&mut self, shared: &Shared) -> bool {
        let interval = self.steps[self.attempt.min(self.steps.len() - 1)];
        self.attempt += 1;
        tokio::select! {
            biased;
            _ = shared.wait_for_stop() => false,
            _ = tokio::time::sleep(interval) => true,
        }
    }
}
