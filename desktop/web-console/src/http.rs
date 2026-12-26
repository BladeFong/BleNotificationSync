//! 内嵌 HTTP 控制台服务：把共享核心的状态、启停与设备管理能力暴露为仅本机回环可访问的
//! HTTP / SSE 接口，并在同一服务上托管浏览器控制台页面。
//!
//! 监听地址与访问令牌均由调用方准备：服务只接受调用方已绑定在 `127.0.0.1` 上的监听器，
//! 端口取自监听器的本地地址并用于 Host 头校验；令牌用于 `/api` 路由鉴权，服务自身不生成令牌。

use std::collections::VecDeque;
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Query, Request, State as AxumState};
use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, HeaderName, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, KeepAliveStream, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ble_notification_core::ble::SERVICE_UUID;
use ble_notification_core::storage::PairedDevice;
use ble_notification_core::{CoreEvent, CoreHandle};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;

/// SSE 连接建立时回放、且环形缓冲保留的最近日志条数
pub const LOG_REPLAY_LIMIT: usize = 200;

/// 服务端向各 SSE 连接广播事件的通道容量；单个连接读取过慢时会在该处丢事件并收到滞后提示
const LIVE_EVENT_CAPACITY: usize = 256;

/// 单个 SSE 连接内部的发送队列容量：页面写端跟不上时由连接任务背压，不阻塞事件收集
const SSE_QUEUE_CAPACITY: usize = 64;

/// SSE 心跳间隔：长时间没有事件时保持连接，并尽早发现对端已经断开
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

/// 页面首页
const INDEX_HTML: &str = include_str!("../web/index.html");
/// 页面脚本
const APP_JS: &str = include_str!("../web/app.js");
/// 页面样式
const STYLES_CSS: &str = include_str!("../web/styles.css");
/// 二维码生成库
const QRCODE_JS: &str = include_str!("../web/qrcode.js");
/// 二维码生成库的 UTF-8 字符串编码支持
const QRCODE_UTF8_JS: &str = include_str!("../web/qrcode_UTF8.js");

const CONTENT_TYPE_HTML: &str = "text/html; charset=utf-8";
const CONTENT_TYPE_CSS: &str = "text/css; charset=utf-8";
const CONTENT_TYPE_JS: &str = "text/javascript; charset=utf-8";

/// 内嵌 HTTP 控制台服务。
///
/// 调用方负责绑定 `127.0.0.1` 上的监听器并生成访问令牌：先 `new`，再把已绑定的
/// [`TcpListener`] 交给 [`ConsoleServer::serve`]。端口取自监听器，用于校验 `/api`
/// 请求的 Host 头；令牌为空时所有 `/api` 请求都会被拒绝。
pub struct ConsoleServer {
    core: CoreHandle,
    token: String,
}

impl ConsoleServer {
    /// 以共享核心句柄与访问令牌创建控制台服务（尚未开始监听）
    pub fn new(core: CoreHandle, token: impl Into<String>) -> Self {
        Self {
            core,
            token: token.into(),
        }
    }

    /// 在调用方已绑定的监听器上运行控制台服务，直到监听器出错或任务被取消。
    ///
    /// 监听器必须绑定在 `127.0.0.1` 上，否则立即返回 `InvalidInput` 错误，不开始服务。
    pub async fn serve(self, listener: TcpListener) -> io::Result<()> {
        let addr = listener.local_addr()?;
        if addr.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("控制台服务只允许监听 127.0.0.1，实际监听地址为 {}", addr),
            ));
        }

        // 事件中心在服务启动时建立：初始状态取核心当前状态，此后持续收集核心事件
        let hub = Arc::new(EventHub::new(self.core.is_service_running()));
        let core_events = self.core.events().subscribe();
        let collector_core = self.core.clone();
        let state = Arc::new(AppState {
            core: self.core,
            token: self.token,
            port: addr.port(),
            hub: Arc::clone(&hub),
        });
        let app = router(state);

        // 事件收集者与服务在同一任务上推进：服务结束时收集循环随之取消，不留下后台任务
        let collector = collect_core_events(core_events, collector_core, hub);
        tokio::pin!(collector);
        tokio::select! {
            result = axum::serve(listener, app) => result,
            _ = &mut collector => Ok(()),
        }
    }
}

/// 各请求处理与鉴权中间件共享的状态
struct AppState {
    core: CoreHandle,
    token: String,
    /// 本机控制台实际监听的端口，用于校验 Host 头
    port: u16,
    hub: Arc<EventHub>,
}

/// `/api/status` 的响应
#[derive(Debug, Serialize)]
struct StatusResponse {
    running: bool,
}

/// `/api/device-info` 的响应：设备名与 GATT 服务 UUID
#[derive(Debug, Serialize)]
struct DeviceInfoResponse {
    name: String,
    uuid: String,
}

/// 成功操作返回的提示文本
#[derive(Debug, Serialize)]
struct MessageResponse {
    message: String,
}

/// 错误响应：`/api` 下的失败统一以该结构返回
#[derive(Debug, Serialize)]
struct ErrorResponse {
    error: String,
}

/// `POST /api/devices/remove` 的请求体
#[derive(Debug, Deserialize)]
struct RemoveDeviceRequest {
    device_id: String,
    package_name: String,
}

/// 路由鉴权时从查询参数读取的令牌（供 EventSource 使用）
#[derive(Debug, Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

/// 接口错误：携带状态码，响应体统一为 `{ "error": "..." }`
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    /// 核心返回错误：请求本身合法但操作未能完成
    fn from_core(message: String) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message,
        }
    }
}

impl From<axum::extract::rejection::JsonRejection> for ApiError {
    fn from(rejection: axum::extract::rejection::JsonRejection) -> Self {
        Self {
            status: rejection.status(),
            message: rejection.body_text(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorResponse {
                error: self.message,
            }),
        )
            .into_response()
    }
}

// ── 事件收集与回放 ──

/// 带有序号的核心事件：序号用于回放快照与实时流之间的去重
#[derive(Debug, Clone)]
struct SequencedEvent {
    seq: u64,
    event: CoreEvent,
}

/// 新建 SSE 连接时一次性取回的回放快照
struct EventSnapshot {
    /// 快照包含的最后一个事件序号；实时流中序号不大于它的都已包含在快照里
    last_seq: u64,
    /// 快照时刻的服务运行状态
    running: bool,
    /// 环形缓冲中保留的最近日志（从旧到新）
    logs: Vec<String>,
}

/// 事件中心内部状态
struct EventHistory {
    /// 下一个待分配的事件序号；从 1 开始，0 表示尚未收集到任何事件
    next_seq: u64,
    last_seq: u64,
    running: bool,
    logs: VecDeque<(u64, String)>,
}

/// 控制台事件中心：持续收集核心事件，维护最近日志与当前状态，并广播给所有 SSE 连接
struct EventHub {
    history: StdMutex<EventHistory>,
    live: broadcast::Sender<SequencedEvent>,
}

impl EventHub {
    fn new(running: bool) -> Self {
        let (live, _) = broadcast::channel(LIVE_EVENT_CAPACITY);
        Self {
            history: StdMutex::new(EventHistory {
                next_seq: 1,
                last_seq: 0,
                running,
                logs: VecDeque::with_capacity(LOG_REPLAY_LIMIT),
            }),
            live,
        }
    }

    /// 登记一条核心事件：写入日志缓冲或更新状态，再带着序号广播。
    /// 广播失败只说明当前没有 SSE 订阅者，历史快照仍然保留该事件的效果
    fn publish(&self, event: CoreEvent) {
        let sequenced = {
            let mut history = self.history.lock().unwrap_or_else(PoisonError::into_inner);
            let seq = history.next_seq;
            history.next_seq += 1;
            history.last_seq = seq;
            match &event {
                CoreEvent::Log(message) => {
                    history.logs.push_back((seq, message.clone()));
                    while history.logs.len() > LOG_REPLAY_LIMIT {
                        history.logs.pop_front();
                    }
                }
                CoreEvent::BleStatus(running) => history.running = *running,
                CoreEvent::DeviceRegistered(_) => {}
            }
            SequencedEvent { seq, event }
        };
        let _ = self.live.send(sequenced);
    }

    /// 取当前回放快照：先订阅实时渠道、再取快照的调用顺序可保证二者衔接不丢事件，
    /// 快照序号以内的重复事件由连接处理逻辑跳过
    fn snapshot(&self) -> EventSnapshot {
        let history = self.history.lock().unwrap_or_else(PoisonError::into_inner);
        EventSnapshot {
            last_seq: history.last_seq,
            running: history.running,
            logs: history.logs.iter().map(|(_, line)| line.clone()).collect(),
        }
    }

    /// 当前服务状态：连接滞后时用于补发一次状态同步
    fn current_running(&self) -> bool {
        self.history
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .running
    }

    fn subscribe(&self) -> broadcast::Receiver<SequencedEvent> {
        self.live.subscribe()
    }
}

/// 持续把核心事件接入事件中心。
/// 订阅落后时丢弃的日志不补发，但状态可能已经变化：按核心当前状态补发一次状态同步。
async fn collect_core_events(
    mut receiver: broadcast::Receiver<CoreEvent>,
    core: CoreHandle,
    hub: Arc<EventHub>,
) {
    loop {
        match receiver.recv().await {
            Ok(event) => hub.publish(event),
            Err(broadcast::error::RecvError::Lagged(_)) => {
                hub.publish(CoreEvent::BleStatus(core.is_service_running()));
            }
            Err(broadcast::error::RecvError::Closed) => {
                // 核心句柄由服务自身持有，正常情况下不会关闭；万一关闭也不结束服务
                std::future::pending::<()>().await;
            }
        }
    }
}

// ── 路由 ──

fn router(state: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/status", get(status))
        .route("/device-info", get(device_info))
        .route("/devices", get(paired_devices))
        .route("/devices/remove", post(remove_device))
        .route("/service/start", post(start_service))
        .route("/service/stop", post(stop_service))
        .route("/events", get(events))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorize,
        ));

    Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/styles.css", get(styles_css))
        .route("/qrcode.js", get(qrcode_js))
        .route("/qrcode_UTF8.js", get(qrcode_utf8_js))
        .nest("/api", api)
        .with_state(state)
}

// ── 鉴权中间件 ──

/// `/api` 路由鉴权：Host 必须指向本机回环的当前端口，令牌可来自 Bearer 头或 `token` 查询参数
async fn authorize(
    AxumState(state): AxumState<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if !host_allowed(request.headers().get(header::HOST), state.port)
        || !token_allowed(&state.token, &request)
    {
        return unauthorized();
    }
    next.run(request).await
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorResponse {
            error: "未授权：访问令牌无效或 Host 不是本机控制台地址".to_string(),
        }),
    )
        .into_response()
}

/// Host 头必须精确指向本机回环地址与当前端口（`127.0.0.1:<port>` 或 `localhost:<port>`）
fn host_allowed(host: Option<&HeaderValue>, port: u16) -> bool {
    let Some(host) = host.and_then(|value| value.to_str().ok()) else {
        return false;
    };
    let host = host.trim();
    host.eq_ignore_ascii_case(&format!("127.0.0.1:{port}"))
        || host.eq_ignore_ascii_case(&format!("localhost:{port}"))
}

fn token_allowed(expected: &str, request: &Request) -> bool {
    // 空令牌不匹配任何请求，避免调用方漏配令牌时把接口敞开
    if expected.is_empty() {
        return false;
    }
    if let Some(provided) = bearer_token(request.headers().get(header::AUTHORIZATION)) {
        if tokens_match(provided, expected) {
            return true;
        }
    }
    if let Some(provided) = query_token(request.uri()) {
        if tokens_match(&provided, expected) {
            return true;
        }
    }
    false
}

fn bearer_token(header: Option<&HeaderValue>) -> Option<&str> {
    let value = header?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

fn query_token(uri: &axum::http::Uri) -> Option<String> {
    let Query(query) = Query::<TokenQuery>::try_from_uri(uri).ok()?;
    query.token.filter(|token| !token.is_empty())
}

/// 常量时间比较令牌，避免按字节提前返回带来的时序差异
fn tokens_match(provided: &str, expected: &str) -> bool {
    let provided = provided.as_bytes();
    let expected = expected.as_bytes();
    if provided.len() != expected.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in provided.iter().zip(expected) {
        difference |= left ^ right;
    }
    difference == 0
}

// ── 页面与静态资源 ──

async fn index() -> Response {
    static_asset(CONTENT_TYPE_HTML, INDEX_HTML)
}

async fn app_js() -> Response {
    static_asset(CONTENT_TYPE_JS, APP_JS)
}

async fn styles_css() -> Response {
    static_asset(CONTENT_TYPE_CSS, STYLES_CSS)
}

async fn qrcode_js() -> Response {
    static_asset(CONTENT_TYPE_JS, QRCODE_JS)
}

async fn qrcode_utf8_js() -> Response {
    static_asset(CONTENT_TYPE_JS, QRCODE_UTF8_JS)
}

/// 内嵌资源响应：内容在编译期打进可执行文件，并禁用缓存以免版本更新后读到旧资源
fn static_asset(content_type: &'static str, body: &'static str) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::OK;
    *response.headers_mut() = headers;
    response
}

// ── API 处理 ──

async fn status(AxumState(state): AxumState<Arc<AppState>>) -> Json<StatusResponse> {
    Json(StatusResponse {
        running: state.core.is_service_running(),
    })
}

async fn device_info(AxumState(state): AxumState<Arc<AppState>>) -> Json<DeviceInfoResponse> {
    let info = state.core.device_info();
    Json(DeviceInfoResponse {
        name: info.name,
        uuid: SERVICE_UUID.to_string(),
    })
}

async fn paired_devices(
    AxumState(state): AxumState<Arc<AppState>>,
) -> Result<Json<Vec<PairedDevice>>, ApiError> {
    state
        .core
        .paired_devices()
        .map(Json)
        .map_err(ApiError::from_core)
}

async fn remove_device(
    AxumState(state): AxumState<Arc<AppState>>,
    payload: Result<Json<RemoveDeviceRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<MessageResponse>, ApiError> {
    let Json(request) = payload?;
    let message = state
        .core
        .remove_paired_device(&request.device_id, &request.package_name)
        .map_err(ApiError::from_core)?;
    Ok(Json(MessageResponse { message }))
}

async fn start_service(
    AxumState(state): AxumState<Arc<AppState>>,
) -> Result<Json<MessageResponse>, ApiError> {
    state.core.start_service().map_err(ApiError::from_core)?;
    Ok(Json(MessageResponse {
        message: "GATT server started".to_string(),
    }))
}

async fn stop_service(
    AxumState(state): AxumState<Arc<AppState>>,
) -> Result<Json<MessageResponse>, ApiError> {
    state.core.stop_service().map_err(ApiError::from_core)?;
    Ok(Json(MessageResponse {
        message: "GATT server stopped".to_string(),
    }))
}

async fn events(
    AxumState(state): AxumState<Arc<AppState>>,
) -> Sse<KeepAliveStream<ReceiverStream<Result<SseEvent, Infallible>>>> {
    // 先订阅实时渠道再取快照：订阅之后产生的事件一定进入实时渠道；
    // 序号不大于快照最后一条的事件已经在回放里，实时流中跳过它们即可无缝衔接
    let hub = Arc::clone(&state.hub);
    let mut live = hub.subscribe();
    let snapshot = hub.snapshot();
    let (sender, receiver) = mpsc::channel::<Result<SseEvent, Infallible>>(SSE_QUEUE_CAPACITY);

    tokio::spawn(async move {
        if sender
            .send(Ok(status_event(snapshot.running)))
            .await
            .is_err()
        {
            return;
        }
        for line in &snapshot.logs {
            if sender.send(Ok(log_event(line))).await.is_err() {
                return;
            }
        }
        let replayed = snapshot.last_seq;
        loop {
            tokio::select! {
                // 页面已经断开：立即结束连接任务，不必等到下一条事件
                _ = sender.closed() => return,
                received = live.recv() => match received {
                    Ok(sequenced) => {
                        if sequenced.seq <= replayed {
                            continue;
                        }
                        if sender
                            .send(Ok(core_event(&sequenced.event)))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        // 连接写端太慢导致部分事件被广播缓冲丢弃：除提示日志外，
                        // 补发当前状态与设备刷新信号，避免页面停留在旧状态或旧设备列表
                        let notice = format!("事件流滞后，已丢弃 {} 条事件", skipped);
                        let catch_up = [
                            log_event(&notice),
                            status_event(hub.current_running()),
                            device_refresh_event(),
                        ];
                        for event in catch_up {
                            if sender.send(Ok(event)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    });

    Sse::new(ReceiverStream::new(receiver))
        .keep_alive(KeepAlive::new().interval(SSE_KEEPALIVE_INTERVAL))
}

// ── SSE 事件编码 ──

/// 把核心事件编码为 SSE 事件：事件名沿用 Tauri 版契约，data 为 JSON 编码后的载荷
fn core_event(event: &CoreEvent) -> SseEvent {
    match event {
        CoreEvent::Log(message) => log_event(message),
        CoreEvent::BleStatus(running) => status_event(*running),
        CoreEvent::DeviceRegistered(payload) => named_event("device-registered", payload),
    }
}

fn status_event(running: bool) -> SseEvent {
    named_event("ble-status-sync", &running)
}

fn log_event(message: &str) -> SseEvent {
    named_event("log-message", message)
}

/// 让页面重新拉取已绑定设备列表的刷新信号，载荷沿用原事件的 JSON 字符串形式
fn device_refresh_event() -> SseEvent {
    named_event("device-registered", "{}")
}

fn named_event(name: &'static str, payload: &(impl Serialize + ?Sized)) -> SseEvent {
    // 字符串与布尔量的 JSON 编码不会失败；编码后不含裸换行，可直接作为单行 data
    let data = serde_json::to_string(payload).expect("SSE 载荷的 JSON 编码不会失败");
    SseEvent::default().event(name).data(data)
}
