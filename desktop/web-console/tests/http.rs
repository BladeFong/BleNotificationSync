//! 内嵌 HTTP 控制台服务：监听约束、鉴权、静态资源、API 契约、JSON 解析拒绝与 SSE 事件流。

mod common;

use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ble_notification_core::ble::SERVICE_UUID;
use ble_notification_core::{CoreEvent, CoreHandle, Notifier, NotifyLog};
use ble_notification_sync_web::http::{ConsoleServer, LOG_REPLAY_LIMIT};
use common::{IsolatedHome, EVENT_TIMEOUT};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::task::JoinHandle;

const TEST_TOKEN: &str = "console-test-token-42";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const HEAVY_TIMEOUT: Duration = Duration::from_secs(30);

// ── 核心与临时目录夹具 ──

struct NoopNotifier;

impl Notifier for NoopNotifier {
    fn send(&self, _log: NotifyLog, _title: &str, _body: &str, _package: Option<&str>) {}
}

/// 只入队、从不调度的异步运行时：核心启动 BLE 服务时拉起的真实蓝牙任务不会执行，
/// 服务运行状态完全由核心状态机与日志事件决定，避免依赖蓝牙硬件
struct ParkedRuntime(Option<tokio::runtime::Runtime>);

impl ParkedRuntime {
    fn new() -> Self {
        Self(Some(
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("创建停泊运行时失败"),
        ))
    }

    fn handle(&self) -> tokio::runtime::Handle {
        self.0.as_ref().expect("停泊运行时仍存活").handle().clone()
    }
}

impl Drop for ParkedRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            // 用例是异步函数，不能在异步上下文中阻塞等待运行时关闭
            runtime.shutdown_background();
        }
    }
}

/// 与被测核心独立的配置路径规则：Windows 用 APPDATA，其余用 HOME/.config
fn config_dir(home: &IsolatedHome) -> PathBuf {
    if cfg!(windows) {
        home.root().join("ble-notification-sync")
    } else {
        home.root().join(".config").join("ble-notification-sync")
    }
}

fn config_file(home: &IsolatedHome) -> PathBuf {
    config_dir(home).join("config.json")
}

fn write_initial_config(home: &IsolatedHome, config: &Value) {
    fs::create_dir_all(config_dir(home)).expect("创建隔离配置目录失败");
    fs::write(
        config_file(home),
        serde_json::to_string_pretty(config).expect("序列化初始配置失败"),
    )
    .expect("写入初始配置失败");
}

fn sample_device(
    device_id: &str,
    device_name: &str,
    app_name: &str,
    package_name: &str,
    paired_at: &str,
) -> Value {
    json!({
        "device_id": device_id,
        "device_name": device_name,
        "app_name": app_name,
        "package_name": package_name,
        "paired_at": paired_at,
    })
}

/// 一个正在运行的测试控制台：环境变量、核心与监听端口都被隔离，结束时中止服务任务
struct TestConsole {
    core: CoreHandle,
    token: String,
    port: u16,
    server: JoinHandle<io::Result<()>>,
    _parked: ParkedRuntime,
    _home: IsolatedHome,
}

impl TestConsole {
    async fn start(initial_config: Option<&Value>, token: &str) -> Self {
        let home = IsolatedHome::acquire("http");
        if let Some(config) = initial_config {
            write_initial_config(&home, config);
        }
        let parked = ParkedRuntime::new();
        let core = CoreHandle::new(Arc::new(NoopNotifier), parked.handle());
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("绑定 127.0.0.1:0 失败");
        let port = listener.local_addr().expect("读取监听地址失败").port();
        let server = ConsoleServer::new(core.clone(), token);
        let handle = tokio::spawn(async move { server.serve(listener).await });
        Self {
            core,
            token: token.to_string(),
            port,
            server: handle,
            _parked: parked,
            _home: home,
        }
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    async fn get_api(&self, path: &str) -> HttpResponse {
        let host = self.host();
        let auth = format!("Bearer {}", self.token);
        request(
            self.port,
            "GET",
            path,
            Some(&host),
            &[("Authorization", auth.as_str())],
            None,
        )
        .await
    }

    async fn post_json(&self, path: &str, payload: &Value) -> HttpResponse {
        let body = serde_json::to_string(payload).expect("序列化请求体失败");
        let host = self.host();
        let auth = format!("Bearer {}", self.token);
        request(
            self.port,
            "POST",
            path,
            Some(&host),
            &[
                ("Authorization", auth.as_str()),
                ("Content-Type", "application/json"),
            ],
            Some(&body),
        )
        .await
    }

    async fn post_empty(&self, path: &str) -> HttpResponse {
        let host = self.host();
        let auth = format!("Bearer {}", self.token);
        request(
            self.port,
            "POST",
            path,
            Some(&host),
            &[("Authorization", auth.as_str())],
            None,
        )
        .await
    }

    async fn connect_events(&self) -> SseClient {
        let host = self.host();
        let path = format!("/api/events?token={}", self.token);
        SseClient::connect(self.port, &path, &host, &[], None).await
    }
}

impl Drop for TestConsole {
    fn drop(&mut self) {
        self.server.abort();
    }
}

// ── 极简 HTTP 客户端 ──

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

impl HttpResponse {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|error| {
            panic!("响应体不是合法 JSON: {:?} ({error})", self.body);
        })
    }

    fn content_type(&self) -> &str {
        self.headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or("")
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn decode_complete_chunked(data: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    let mut position = 0;
    loop {
        let line_end = find_subslice(&data[position..], b"\r\n")
            .map(|offset| position + offset)
            .unwrap_or_else(|| {
                panic!(
                    "chunked 响应缺少 chunk 长度行: {:?}",
                    String::from_utf8_lossy(data)
                )
            });
        let line = std::str::from_utf8(&data[position..line_end]).expect("chunk 长度行应为 ASCII");
        let size_text = line.split(';').next().unwrap_or(line).trim();
        let size = usize::from_str_radix(size_text, 16)
            .unwrap_or_else(|_| panic!("非法 chunk 长度: {size_text:?}"));
        position = line_end + 2;
        if size == 0 {
            break;
        }
        let chunk_end = position + size;
        assert!(chunk_end <= data.len(), "chunk 数据不完整");
        output.extend_from_slice(&data[position..chunk_end]);
        position = chunk_end;
        assert_eq!(
            &data[position..position + 2],
            b"\r\n",
            "chunk 数据后应跟 CRLF"
        );
        position += 2;
    }
    output
}

fn parse_response(bytes: &[u8]) -> HttpResponse {
    let header_end = find_subslice(bytes, b"\r\n\r\n").unwrap_or_else(|| {
        panic!(
            "HTTP 响应缺少头部终止符: {:?}",
            String::from_utf8_lossy(bytes)
        )
    });
    let head = std::str::from_utf8(&bytes[..header_end]).expect("HTTP 响应头应为 UTF-8");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("HTTP 响应缺少状态行");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|text| text.parse().ok())
        .unwrap_or_else(|| panic!("非法 HTTP 状态行: {status_line:?}"));
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let mut body = bytes[header_end + 4..].to_vec();
    if headers
        .get("transfer-encoding")
        .map(|value| value.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false)
    {
        body = decode_complete_chunked(&body);
    }
    let body =
        String::from_utf8(body).unwrap_or_else(|error| panic!("HTTP 响应体不是 UTF-8: {error}"));
    HttpResponse {
        status,
        headers,
        body,
    }
}

async fn request(
    port: u16,
    method: &str,
    path: &str,
    host: Option<&str>,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> HttpResponse {
    let mut raw = String::new();
    raw.push_str(&format!("{method} {path} HTTP/1.1\r\n"));
    if let Some(host) = host {
        raw.push_str(&format!("Host: {host}\r\n"));
    }
    raw.push_str("Connection: close\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        raw.push_str(&format!("Content-Length: {}\r\n", body.len()));
    } else if method == "POST" {
        raw.push_str("Content-Length: 0\r\n");
    }
    raw.push_str("\r\n");
    if let Some(body) = body {
        raw.push_str(body);
    }

    let mut stream = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .await
        .expect("连接控制台端口失败");
    stream
        .write_all(raw.as_bytes())
        .await
        .expect("写入 HTTP 请求失败");
    let mut bytes = Vec::new();
    match tokio::time::timeout(REQUEST_TIMEOUT, stream.read_to_end(&mut bytes)).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => panic!("读取 HTTP 响应失败: {error}"),
        Err(_) => panic!("读取 HTTP 响应超时"),
    }
    parse_response(&bytes)
}

// ── 极简 SSE 客户端 ──

#[derive(Debug, Clone, PartialEq, Eq)]
struct SseEvent {
    event: Option<String>,
    data: String,
}

struct SseClient {
    stream: TcpStream,
    raw: Vec<u8>,
    decoded: Vec<u8>,
    chunked: bool,
    finished: bool,
}

impl SseClient {
    async fn connect(
        port: u16,
        path: &str,
        host: &str,
        headers: &[(&str, &str)],
        recv_buffer: Option<u32>,
    ) -> Self {
        let socket = TcpSocket::new_v4().expect("创建 TCP socket 失败");
        if let Some(size) = recv_buffer {
            socket
                .set_recv_buffer_size(size)
                .expect("设置接收缓冲大小失败");
        }
        let stream = socket
            .connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
            .await
            .expect("连接 SSE 端口失败");

        let mut raw_request =
            format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nAccept: text/event-stream\r\n");
        for (name, value) in headers {
            raw_request.push_str(&format!("{name}: {value}\r\n"));
        }
        raw_request.push_str("\r\n");

        let mut client = Self {
            stream,
            raw: Vec::new(),
            decoded: Vec::new(),
            chunked: false,
            finished: false,
        };
        client
            .stream
            .write_all(raw_request.as_bytes())
            .await
            .expect("写入 SSE 请求失败");

        let mut head_buf = Vec::new();
        let mut temp = [0u8; 4096];
        let header_end = loop {
            let read = tokio::time::timeout(REQUEST_TIMEOUT, client.stream.read(&mut temp))
                .await
                .expect("等待 SSE 响应头超时")
                .expect("读取 SSE 响应头失败");
            if read == 0 {
                panic!("SSE 连接在收到响应头前关闭");
            }
            head_buf.extend_from_slice(&temp[..read]);
            if let Some(position) = find_subslice(&head_buf, b"\r\n\r\n") {
                break position;
            }
        };

        let head = std::str::from_utf8(&head_buf[..header_end]).expect("SSE 响应头应为 UTF-8");
        let mut lines = head.split("\r\n");
        let status_line = lines.next().expect("SSE 响应缺少状态行");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|text| text.parse().ok())
            .unwrap_or_else(|| panic!("非法 SSE 状态行: {status_line:?}"));
        let mut headers_map = HashMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers_map.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        assert_eq!(
            status, 200,
            "SSE 连接应返回 200，实际状态行 {status_line:?}，响应头 {headers_map:?}"
        );
        let content_type = headers_map
            .get("content-type")
            .map(String::as_str)
            .unwrap_or("");
        assert!(
            content_type.starts_with("text/event-stream"),
            "SSE Content-Type 应为 text/event-stream，实际 {content_type:?}"
        );
        client.chunked = headers_map
            .get("transfer-encoding")
            .map(|value| value.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false);
        let leftover = head_buf[header_end + 4..].to_vec();
        client.raw.extend_from_slice(&leftover);
        client.decode_available();
        client
    }

    fn decode_available(&mut self) {
        if !self.chunked {
            self.decoded.extend_from_slice(&self.raw);
            self.raw.clear();
            return;
        }
        loop {
            let Some(line_end) = find_subslice(&self.raw, b"\r\n") else {
                return;
            };
            let line = std::str::from_utf8(&self.raw[..line_end])
                .expect("chunk 长度行应为 ASCII")
                .to_string();
            let size_text = line.split(';').next().unwrap_or(&line).trim();
            let size = usize::from_str_radix(size_text, 16)
                .unwrap_or_else(|_| panic!("非法 chunk 长度: {size_text:?}"));
            if size == 0 {
                self.raw.clear();
                self.finished = true;
                return;
            }
            let total = line_end + 2 + size + 2;
            if self.raw.len() < total {
                return;
            }
            let data = self.raw[line_end + 2..line_end + 2 + size].to_vec();
            self.decoded.extend_from_slice(&data);
            self.raw.drain(..total);
        }
    }

    fn take_block(&mut self) -> Option<String> {
        let lf = find_subslice(&self.decoded, b"\n\n");
        let crlf = find_subslice(&self.decoded, b"\r\n\r\n");
        let (start, end) = match (lf, crlf) {
            (Some(a), Some(b)) => {
                if a < b {
                    (a, a + 2)
                } else {
                    (b, b + 4)
                }
            }
            (Some(a), None) => (a, a + 2),
            (None, Some(b)) => (b, b + 4),
            (None, None) => return None,
        };
        let block = String::from_utf8(self.decoded[..start].to_vec()).expect("SSE 内容应为 UTF-8");
        self.decoded.drain(..end);
        Some(block)
    }

    async fn next_event(&mut self, timeout: Duration) -> SseEvent {
        let deadline = Instant::now() + timeout;
        loop {
            while let Some(block) = self.take_block() {
                if let Some(event) = parse_sse_block(&block) {
                    return event;
                }
            }
            if self.finished {
                panic!("SSE 连接在期待的事件到达前关闭");
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                panic!("等待 SSE 事件超时");
            };
            if remaining.is_zero() {
                panic!("等待 SSE 事件超时");
            }
            let mut temp = [0u8; 16 * 1024];
            match tokio::time::timeout(remaining, self.stream.read(&mut temp)).await {
                Ok(Ok(0)) => {
                    self.finished = true;
                }
                Ok(Ok(read)) => {
                    self.raw.extend_from_slice(&temp[..read]);
                    self.decode_available();
                }
                Ok(Err(error)) => panic!("读取 SSE 流失败: {error}"),
                Err(_) => panic!("等待 SSE 事件超时"),
            }
        }
    }
}

fn parse_sse_block(block: &str) -> Option<SseEvent> {
    let mut event_name = None;
    let mut data_lines = Vec::new();
    for raw_line in block.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let Some((field, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => event_name = Some(value.to_string()),
            "data" => data_lines.push(value),
            _ => {}
        }
    }
    if event_name.is_none() && data_lines.is_empty() {
        // 只有注释的块（心跳）忽略
        return None;
    }
    Some(SseEvent {
        event: event_name,
        data: data_lines.join("\n"),
    })
}

fn parse_json_data(event: &SseEvent) -> Value {
    serde_json::from_str(&event.data)
        .unwrap_or_else(|error| panic!("SSE data 应为合法 JSON: {:?} ({error})", event.data))
}

fn expect_status_event(event: &SseEvent, expected: bool) {
    assert_eq!(
        event.event.as_deref(),
        Some("ble-status-sync"),
        "事件名不符: {:?}",
        event
    );
    assert_eq!(
        parse_json_data(event),
        Value::Bool(expected),
        "状态载荷不符: {:?}",
        event
    );
}

fn expect_log_event(event: &SseEvent, expected: &str) {
    assert_eq!(
        event.event.as_deref(),
        Some("log-message"),
        "事件名不符: {:?}",
        event
    );
    assert_eq!(
        parse_json_data(event),
        Value::String(expected.to_string()),
        "日志载荷不符: {:?}",
        event
    );
}

fn expect_device_refresh_event(event: &SseEvent) {
    assert_eq!(
        event.event.as_deref(),
        Some("device-registered"),
        "事件名不符: {:?}",
        event
    );
    assert_eq!(
        parse_json_data(event),
        Value::String("{}".to_string()),
        "刷新信号载荷应为 JSON 字符串 \"{{}}\": {:?}",
        event
    );
}

fn assert_error_response(response: &HttpResponse, expected_status: u16) -> String {
    assert_eq!(
        response.status, expected_status,
        "响应状态不符，body: {}",
        response.body
    );
    assert!(
        response.content_type().starts_with("application/json"),
        "错误响应 Content-Type 应为 JSON，实际: {:?}",
        response.headers
    );
    let value = response.json();
    let object = value.as_object().expect("错误响应应为 JSON 对象");
    assert_eq!(object.len(), 1, "错误响应只应包含 error 字段: {value}");
    let error = object
        .get("error")
        .and_then(Value::as_str)
        .expect("error 应为字符串");
    assert!(!error.is_empty(), "error 不应为空");
    error.to_string()
}

fn assert_message_response(response: &HttpResponse) {
    assert_eq!(
        response.status, 200,
        "成功响应应为 200，实际 body: {}",
        response.body
    );
    let value = response.json();
    let object = value.as_object().expect("成功响应应为 JSON 对象");
    assert_eq!(object.len(), 1, "成功响应只应包含 message 字段: {value}");
    let message = object
        .get("message")
        .and_then(Value::as_str)
        .expect("message 应为字符串");
    assert!(!message.is_empty(), "message 不应为空: {value}");
}

// ── 监听器约束 ──

#[tokio::test]
async fn serve_rejects_listeners_not_bound_to_ipv4_loopback() {
    let _home = IsolatedHome::acquire("http-listener");
    let parked = ParkedRuntime::new();
    let core = CoreHandle::new(Arc::new(NoopNotifier), parked.handle());

    let wildcard = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
        .await
        .expect("绑定 0.0.0.0 监听器失败");
    let error = ConsoleServer::new(core.clone(), TEST_TOKEN)
        .serve(wildcard)
        .await
        .expect_err("绑定 0.0.0.0 的监听器应被拒绝");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(
        error.to_string().contains("127.0.0.1"),
        "错误信息应说明只允许 127.0.0.1: {error}"
    );

    let ipv6 = TcpListener::bind((Ipv6Addr::LOCALHOST, 0))
        .await
        .expect("绑定 IPv6 回环监听器失败");
    let error = ConsoleServer::new(core, TEST_TOKEN)
        .serve(ipv6)
        .await
        .expect_err("IPv6 回环监听器应被拒绝");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

// ── 静态资源 ──

#[tokio::test]
async fn static_assets_are_served_without_token_and_security_headers() {
    let console = TestConsole::start(None, TEST_TOKEN).await;
    let host = console.host();

    let assets = [
        (
            "/",
            "text/html; charset=utf-8",
            include_str!("../web/index.html"),
        ),
        (
            "/app.js",
            "text/javascript; charset=utf-8",
            include_str!("../web/app.js"),
        ),
        (
            "/styles.css",
            "text/css; charset=utf-8",
            include_str!("../web/styles.css"),
        ),
        (
            "/qrcode.js",
            "text/javascript; charset=utf-8",
            include_str!("../web/qrcode.js"),
        ),
        (
            "/qrcode_UTF8.js",
            "text/javascript; charset=utf-8",
            include_str!("../web/qrcode_UTF8.js"),
        ),
    ];

    for (path, expected_content_type, expected_body) in assets {
        let response = request(console.port, "GET", path, Some(&host), &[], None).await;
        assert_eq!(response.status, 200, "{path} 应无需令牌即可访问");
        assert_eq!(
            response.content_type(),
            expected_content_type,
            "{path} Content-Type 不符，实际头部: {:?}",
            response.headers
        );
        assert_eq!(
            response.headers.get("cache-control").map(String::as_str),
            Some("no-store"),
            "{path} 应禁用缓存"
        );
        assert_eq!(
            response
                .headers
                .get("x-content-type-options")
                .map(String::as_str),
            Some("nosniff"),
            "{path} 应禁止 MIME 嗅探"
        );
        assert_eq!(
            response.headers.get("referrer-policy").map(String::as_str),
            Some("no-referrer"),
            "{path} 应禁止携带 Referer"
        );
        assert_eq!(
            response.body, expected_body,
            "{path} 响应内容应与内嵌源文件一致"
        );
    }
}

// ── 鉴权与 Host 校验 ──

#[tokio::test]
async fn api_rejects_missing_wrong_and_empty_tokens() {
    let suffix = std::process::id().to_string();
    let device = sample_device(
        &format!("http-auth-{suffix}"),
        "Pixel 9",
        "聊天",
        &format!("com.example.http{suffix}.chat"),
        "2026-01-02T03:04:05+00:00",
    );
    let config = json!({ "silent_mode": true, "devices": [device] });
    let console = TestConsole::start(Some(&config), TEST_TOKEN).await;
    let host = console.host();
    let wrong_auth = "Bearer wrong-token";
    let remove_body = r#"{"device_id":"dev","package_name":"pkg"}"#;

    let routes: [(&str, &str, Option<&str>); 7] = [
        ("GET", "/api/status", None),
        ("GET", "/api/device-info", None),
        ("GET", "/api/devices", None),
        ("POST", "/api/devices/remove", Some(remove_body)),
        ("POST", "/api/service/start", None),
        ("POST", "/api/service/stop", None),
        ("GET", "/api/events", None),
    ];

    for (method, path, body) in routes {
        let content_headers: Vec<(&str, &str)> = if body.is_some() {
            vec![("Content-Type", "application/json")]
        } else {
            Vec::new()
        };

        let response = request(
            console.port,
            method,
            path,
            Some(&host),
            &content_headers,
            body,
        )
        .await;
        assert_error_response(&response, 401);

        let mut headers = content_headers.clone();
        headers.push(("Authorization", wrong_auth));
        let response = request(console.port, method, path, Some(&host), &headers, body).await;
        assert_error_response(&response, 401);
    }

    for path in [
        "/api/status?token=wrong-token",
        "/api/devices?token=wrong-token",
        "/api/events?token=wrong-token",
    ] {
        let response = request(console.port, "GET", path, Some(&host), &[], None).await;
        assert_error_response(&response, 401);
    }
    for path in ["/api/status?token=", "/api/events?token="] {
        let response = request(console.port, "GET", path, Some(&host), &[], None).await;
        assert_error_response(&response, 401);
    }

    // 鉴权先于请求体解析：未授权请求即使带非法 JSON 也应返回 401 而不是解析错误
    let response = request(
        console.port,
        "POST",
        "/api/devices/remove",
        Some(&host),
        &[("Content-Type", "application/json")],
        Some("{bad json"),
    )
    .await;
    assert_error_response(&response, 401);

    // 被拒绝的请求不能产生任何副作用：设备列表保持不变、服务未被启动
    let response = console.get_api("/api/devices").await;
    assert_eq!(response.status, 200);
    let devices = response.json();
    assert_eq!(
        devices.as_array().map(Vec::len),
        Some(1),
        "设备列表不应被未授权请求改动: {devices}"
    );
    let response = console.get_api("/api/status").await;
    assert_eq!(response.json(), json!({ "running": false }));
}

#[tokio::test]
async fn empty_configured_token_rejects_all_api_requests() {
    let console = TestConsole::start(None, "").await;
    let host = console.host();
    let bearer_any = format!("Bearer {TEST_TOKEN}");
    let query_any = format!("/api/status?token={TEST_TOKEN}");
    let query_events_any = format!("/api/events?token={TEST_TOKEN}");

    let cases: Vec<(&str, String, Vec<(String, String)>)> = vec![
        ("GET", "/api/status".to_string(), Vec::new()),
        (
            "GET",
            "/api/status".to_string(),
            vec![("Authorization".to_string(), bearer_any.clone())],
        ),
        (
            "GET",
            "/api/status".to_string(),
            vec![("Authorization".to_string(), "Bearer ".to_string())],
        ),
        ("GET", query_any, Vec::new()),
        ("GET", "/api/status?token=".to_string(), Vec::new()),
        (
            "GET",
            "/api/devices".to_string(),
            vec![("Authorization".to_string(), bearer_any.clone())],
        ),
        ("GET", query_events_any, Vec::new()),
        (
            "POST",
            "/api/service/start".to_string(),
            vec![("Authorization".to_string(), bearer_any)],
        ),
    ];

    for (method, path, headers) in &cases {
        let header_refs: Vec<(&str, &str)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        let response = request(console.port, method, path, Some(&host), &header_refs, None).await;
        assert_error_response(&response, 401);
    }

    // 静态页面不要求令牌，空令牌配置下仍可访问
    let response = request(console.port, "GET", "/", Some(&host), &[], None).await;
    assert_eq!(response.status, 200);
}

#[tokio::test]
async fn api_accepts_bearer_and_query_tokens_with_allowed_hosts() {
    let console = TestConsole::start(None, TEST_TOKEN).await;
    let port = console.port;
    let host_ip = format!("127.0.0.1:{port}");
    let host_local = format!("localhost:{port}");
    let bearer = format!("Bearer {TEST_TOKEN}");

    let response = request(
        port,
        "GET",
        "/api/status",
        Some(&host_ip),
        &[("Authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({ "running": false }));

    let response = request(
        port,
        "GET",
        "/api/devices",
        Some(&host_local),
        &[("Authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!([]));

    let response = request(
        port,
        "GET",
        &format!("/api/device-info?token={TEST_TOKEN}"),
        Some(&host_ip),
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json()["uuid"], SERVICE_UUID);

    let response = request(
        port,
        "GET",
        &format!("/api/status?token={TEST_TOKEN}"),
        Some(&host_local),
        &[],
        None,
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({ "running": false }));
}

#[tokio::test]
async fn host_header_must_match_loopback_host_and_listener_port() {
    let console = TestConsole::start(None, TEST_TOKEN).await;
    let port = console.port;
    assert_ne!(port, 0, "绑定 127.0.0.1:0 后应取得实际端口");
    let bearer = format!("Bearer {TEST_TOKEN}");
    let other_port = if port == 1 { 2 } else { 1 };

    for host in [format!("127.0.0.1:{port}"), format!("localhost:{port}")] {
        let response = request(
            port,
            "GET",
            "/api/status",
            Some(host.as_str()),
            &[("Authorization", bearer.as_str())],
            None,
        )
        .await;
        assert_eq!(response.status, 200, "Host {host} 应通过校验");
    }

    let rejected_hosts = [
        format!("evil.example:{port}"),
        format!("127.0.0.1:{other_port}"),
        format!("localhost:{other_port}"),
        "127.0.0.1".to_string(),
        "localhost".to_string(),
        format!("127.0.0.2:{port}"),
        format!("sub.localhost:{port}"),
    ];
    for host in &rejected_hosts {
        let response = request(
            port,
            "GET",
            "/api/status",
            Some(host.as_str()),
            &[("Authorization", bearer.as_str())],
            None,
        )
        .await;
        assert_error_response(&response, 401);
    }

    // 缺少 Host 头：HTTP/1.1 协议层可能先拒绝，但绝不能放行到接口
    let response = request(
        port,
        "GET",
        "/api/status",
        None,
        &[("Authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_error_response(&response, 401);

    // 查询参数令牌同样不能绕过 Host 校验
    let evil_host = format!("evil.example:{port}");
    let response = request(
        port,
        "GET",
        &format!("/api/status?token={TEST_TOKEN}"),
        Some(evil_host.as_str()),
        &[],
        None,
    )
    .await;
    assert_error_response(&response, 401);
    let response = request(
        port,
        "GET",
        &format!("/api/events?token={TEST_TOKEN}"),
        Some(evil_host.as_str()),
        &[],
        None,
    )
    .await;
    assert_error_response(&response, 401);
}

// ── API 契约 ──

#[tokio::test]
async fn status_endpoint_tracks_service_start_and_stop() {
    let console = TestConsole::start(None, TEST_TOKEN).await;

    let response = console.get_api("/api/status").await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({ "running": false }));

    let response = console.post_empty("/api/service/start").await;
    assert_message_response(&response);

    let response = console.get_api("/api/status").await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({ "running": true }));

    let response = console.post_empty("/api/service/stop").await;
    assert_message_response(&response);

    let response = console.get_api("/api/status").await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({ "running": false }));
}

#[tokio::test]
async fn device_info_returns_device_name_and_service_uuid() {
    let console = TestConsole::start(None, TEST_TOKEN).await;

    let response = console.get_api("/api/device-info").await;
    assert_eq!(response.status, 200);
    let info = response.json();
    let object = info.as_object().expect("设备信息应为 JSON 对象");
    assert_eq!(object.len(), 2, "设备信息只应包含 name 与 uuid: {info}");
    assert!(
        object.get("name").map(Value::is_string).unwrap_or(false),
        "name 应为字符串: {info}"
    );
    assert_eq!(
        object.get("uuid"),
        Some(&Value::String(SERVICE_UUID.to_string()))
    );
}

#[tokio::test]
async fn paired_devices_endpoint_returns_snake_case_devices_from_config() {
    let first = sample_device(
        "android-id-1",
        "Pixel 9",
        "聊天",
        "com.example.chat",
        "2026-01-02T03:04:05+00:00",
    );
    let second = sample_device(
        "android-id-2",
        "Mate 60",
        "消息",
        "com.example.msg",
        "2026-02-03T04:05:06+00:00",
    );
    let config = json!({
        "silent_mode": true,
        "devices": [first.clone(), second.clone()],
    });
    let console = TestConsole::start(Some(&config), TEST_TOKEN).await;

    let response = console.get_api("/api/devices").await;
    assert_eq!(response.status, 200);
    let value = response.json();
    let mut devices = value.as_array().expect("设备列表应为数组").clone();
    devices.sort_by(|left, right| left["device_id"].as_str().cmp(&right["device_id"].as_str()));
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0], first);
    assert_eq!(devices[1], second);
}

#[tokio::test]
async fn paired_devices_endpoint_returns_empty_array_without_config() {
    let console = TestConsole::start(None, TEST_TOKEN).await;

    let response = console.get_api("/api/devices").await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!([]));
}

#[tokio::test]
async fn remove_device_updates_list_and_persists_config() {
    let suffix = std::process::id().to_string();
    let first = sample_device(
        &format!("http-remove-{suffix}-1"),
        "Pixel 9",
        "聊天",
        &format!("com.example.http{suffix}.chat"),
        "2026-01-02T03:04:05+00:00",
    );
    let second = sample_device(
        &format!("http-remove-{suffix}-2"),
        "Mate 60",
        "消息",
        &format!("com.example.http{suffix}.msg"),
        "2026-02-03T04:05:06+00:00",
    );
    let config = json!({
        "silent_mode": true,
        "devices": [first.clone(), second.clone()],
    });
    let console = TestConsole::start(Some(&config), TEST_TOKEN).await;

    let payload = json!({
        "device_id": first["device_id"],
        "package_name": first["package_name"],
    });
    let response = console.post_json("/api/devices/remove", &payload).await;
    assert_message_response(&response);

    let response = console.get_api("/api/devices").await;
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!([second]));

    let saved: Value = serde_json::from_str(
        &fs::read_to_string(config_file(&console._home)).expect("配置文件应存在"),
    )
    .expect("配置文件应为合法 JSON");
    assert_eq!(saved["silent_mode"], json!(true));
    let saved_devices = saved["devices"].as_array().expect("配置中应有设备列表");
    assert_eq!(saved_devices.len(), 1);
    assert_eq!(saved_devices[0]["device_id"], second["device_id"]);

    // 移除不存在的设备同样返回成功提示，且不影响现有设备
    let payload = json!({
        "device_id": "no-such-device",
        "package_name": "com.example.none",
    });
    let response = console.post_json("/api/devices/remove", &payload).await;
    assert_message_response(&response);
    let response = console.get_api("/api/devices").await;
    assert_eq!(response.json(), json!([second]));
}

#[tokio::test]
async fn stop_service_returns_error_json_when_not_running() {
    let console = TestConsole::start(None, TEST_TOKEN).await;

    let response = console.post_empty("/api/service/stop").await;
    let error = assert_error_response(&response, 400);
    assert_eq!(error, "Server not running");

    let response = console.get_api("/api/status").await;
    assert_eq!(response.json(), json!({ "running": false }));
}

#[tokio::test]
async fn remove_device_reports_json_rejection_status_and_error_body() {
    let console = TestConsole::start(None, TEST_TOKEN).await;
    let host = console.host();
    let auth = format!("Bearer {}", console.token);

    let cases: [(&str, Option<&str>, &str, u16); 6] = [
        (
            "/api/devices/remove",
            Some("application/json"),
            "{not json",
            400,
        ),
        (
            "/api/devices/remove",
            Some("application/json"),
            r#"{"device_id":"only-id"}"#,
            422,
        ),
        (
            "/api/devices/remove",
            Some("application/json"),
            r#"{"package_name":"only-package"}"#,
            422,
        ),
        (
            "/api/devices/remove",
            Some("text/plain"),
            r#"{"device_id":"dev","package_name":"pkg"}"#,
            415,
        ),
        (
            "/api/devices/remove",
            None,
            r#"{"device_id":"dev","package_name":"pkg"}"#,
            415,
        ),
        ("/api/devices/remove", Some("application/json"), "null", 422),
    ];

    for (path, content_type, body, expected_status) in cases {
        let headers: Vec<(&str, &str)> = match content_type {
            Some(value) => vec![("Authorization", auth.as_str()), ("Content-Type", value)],
            None => vec![("Authorization", auth.as_str())],
        };
        let response = request(
            console.port,
            "POST",
            path,
            Some(&host),
            &headers,
            Some(body),
        )
        .await;
        assert_error_response(&response, expected_status);
    }

    // 非法请求不能改动设备列表
    let response = console.get_api("/api/devices").await;
    assert_eq!(response.json(), json!([]));
}

// ── SSE 事件流 ──

#[tokio::test]
async fn sse_replays_status_then_logs_and_streams_live_events() {
    let console = TestConsole::start(None, TEST_TOKEN).await;

    let mut live = console.connect_events().await;
    let first = live.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&first, false);

    let special_log = "含\"引号\"与\n换行";
    console
        .core
        .events()
        .emit(CoreEvent::Log("日志一".to_string()));
    console
        .core
        .events()
        .emit(CoreEvent::Log(special_log.to_string()));
    console.core.events().emit(CoreEvent::BleStatus(true));
    console.core.events().emit(CoreEvent::DeviceRegistered(
        r#"{"device_id":"d1","device_name":"Pixel 9"}"#.to_string(),
    ));

    let event = live.next_event(EVENT_TIMEOUT).await;
    expect_log_event(&event, "日志一");
    let event = live.next_event(EVENT_TIMEOUT).await;
    assert_eq!(event.event.as_deref(), Some("log-message"));
    assert!(
        !event.data.contains('\n'),
        "含换行的日志消息应编码为单行 JSON data，实际: {:?}",
        event.data
    );
    assert_eq!(
        parse_json_data(&event),
        Value::String(special_log.to_string())
    );
    let event = live.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&event, true);
    let event = live.next_event(EVENT_TIMEOUT).await;
    assert_eq!(event.event.as_deref(), Some("device-registered"));
    assert_eq!(
        parse_json_data(&event),
        Value::String(r#"{"device_id":"d1","device_name":"Pixel 9"}"#.to_string())
    );

    // 新连接：首条是当前状态，随后按从旧到新回放日志（不重放状态与设备事件）
    let mut replay = console.connect_events().await;
    let first = replay.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&first, true);
    let event = replay.next_event(EVENT_TIMEOUT).await;
    expect_log_event(&event, "日志一");
    let event = replay.next_event(EVENT_TIMEOUT).await;
    assert_eq!(event.event.as_deref(), Some("log-message"));
    assert_eq!(
        parse_json_data(&event),
        Value::String(special_log.to_string())
    );

    // 回放后继续接收实时事件
    console
        .core
        .events()
        .emit(CoreEvent::Log("日志三".to_string()));
    console.core.events().emit(CoreEvent::BleStatus(false));
    let event = replay.next_event(EVENT_TIMEOUT).await;
    expect_log_event(&event, "日志三");
    let event = replay.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&event, false);
}

#[tokio::test]
async fn sse_replays_at_most_limit_recent_logs_in_order() {
    assert_eq!(LOG_REPLAY_LIMIT, 200);
    let console = TestConsole::start(None, TEST_TOKEN).await;

    let mut helper = console.connect_events().await;
    let first = helper.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&first, false);

    let total = LOG_REPLAY_LIMIT + 25;
    for index in 0..total {
        console
            .core
            .events()
            .emit(CoreEvent::Log(format!("replay-{index}")));
        if index % 16 == 0 {
            tokio::task::yield_now().await;
        }
    }
    // 通过已有连接确认事件中心已经收集完全部日志
    for index in 0..total {
        let event = helper.next_event(EVENT_TIMEOUT).await;
        expect_log_event(&event, &format!("replay-{index}"));
    }
    drop(helper);

    let mut replay = console.connect_events().await;
    let first = replay.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&first, false);
    for index in (total - LOG_REPLAY_LIMIT)..total {
        let event = replay.next_event(EVENT_TIMEOUT).await;
        expect_log_event(&event, &format!("replay-{index}"));
    }

    // 若多回放了更早的日志，下一条事件就会是旧日志而不是这条实时日志
    console
        .core
        .events()
        .emit(CoreEvent::Log("after-replay".to_string()));
    let event = replay.next_event(EVENT_TIMEOUT).await;
    expect_log_event(&event, "after-replay");
}

#[tokio::test]
async fn sse_connection_does_not_lose_or_duplicate_events_during_replay() {
    let console = TestConsole::start(None, TEST_TOKEN).await;

    let mut helper = console.connect_events().await;
    let first = helper.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&first, false);

    let pre_count = 150;
    for index in 0..pre_count {
        console
            .core
            .events()
            .emit(CoreEvent::Log(format!("pre-{index}")));
        if index % 16 == 0 {
            tokio::task::yield_now().await;
        }
    }
    for index in 0..pre_count {
        let event = helper.next_event(EVENT_TIMEOUT).await;
        expect_log_event(&event, &format!("pre-{index}"));
    }
    drop(helper);

    // 连接建立（回放快照已返回）后并发产生新日志，与回放过程交叠
    let mut replay = console.connect_events().await;
    let during_count = 40;
    let emitter_core = console.core.clone();
    let emitter = tokio::spawn(async move {
        for index in 0..during_count {
            emitter_core
                .events()
                .emit(CoreEvent::Log(format!("during-{index}")));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });

    let first = replay.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&first, false);
    for index in 0..pre_count {
        let event = replay.next_event(EVENT_TIMEOUT).await;
        expect_log_event(&event, &format!("pre-{index}"));
    }
    for index in 0..during_count {
        let event = replay.next_event(EVENT_TIMEOUT).await;
        expect_log_event(&event, &format!("during-{index}"));
    }
    emitter.await.expect("日志发射任务应正常结束");

    // 序列中不能夹带重复事件
    console
        .core
        .events()
        .emit(CoreEvent::Log("sentinel".to_string()));
    let event = replay.next_event(EVENT_TIMEOUT).await;
    expect_log_event(&event, "sentinel");
}

#[tokio::test]
async fn sse_broadcasts_to_multiple_clients_and_survives_disconnection() {
    let console = TestConsole::start(None, TEST_TOKEN).await;
    let host = console.host();
    let baseline_tasks = tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks();

    let mut first = console.connect_events().await;
    let event = first.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&event, false);

    let auth = format!("Bearer {}", console.token);
    let mut second = SseClient::connect(
        console.port,
        "/api/events",
        &host,
        &[("Authorization", auth.as_str())],
        None,
    )
    .await;
    let event = second.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&event, false);

    console
        .core
        .events()
        .emit(CoreEvent::Log("广播一".to_string()));
    console.core.events().emit(CoreEvent::BleStatus(true));
    for client in [&mut first, &mut second] {
        let event = client.next_event(EVENT_TIMEOUT).await;
        expect_log_event(&event, "广播一");
        let event = client.next_event(EVENT_TIMEOUT).await;
        expect_status_event(&event, true);
    }

    // 主动断开第一个客户端后，服务端仍应继续向剩余客户端广播
    drop(first);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let alive = tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks();
        if alive <= baseline_tasks + 2 {
            break;
        }
        if Instant::now() >= deadline {
            panic!(
                "断开客户端后其连接与事件任务未及时结束：基线 {}，仍存活 {}",
                baseline_tasks, alive
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    console
        .core
        .events()
        .emit(CoreEvent::Log("断开后广播".to_string()));
    console.core.events().emit(CoreEvent::BleStatus(false));
    let event = second.next_event(EVENT_TIMEOUT).await;
    expect_log_event(&event, "断开后广播");
    let event = second.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&event, false);

    // 断开客户端后新连接仍可正常回放状态与日志
    let mut third = console.connect_events().await;
    let event = third.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&event, false);
    let event = third.next_event(EVENT_TIMEOUT).await;
    expect_log_event(&event, "广播一");
    let event = third.next_event(EVENT_TIMEOUT).await;
    expect_log_event(&event, "断开后广播");
    assert!(
        !console.server.is_finished(),
        "单个客户端断开不应结束整个控制台服务"
    );
}

#[tokio::test]
async fn sse_lagged_connection_receives_notice_status_and_device_refresh() {
    let console = TestConsole::start(None, TEST_TOKEN).await;
    let host = console.host();

    let mut observer = console.connect_events().await;
    let event = observer.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&event, false);

    console.core.start_service().expect("未运行时应能启动");
    let event = observer.next_event(EVENT_TIMEOUT).await;
    expect_log_event(&event, "正在启动服务...");
    let event = observer.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&event, true);

    // 用足够大的回放日志把不读取数据的连接任务堵在回放阶段
    let big_len = 64 * 1024;
    for index in 0..LOG_REPLAY_LIMIT {
        let prefix = format!("big-{index}-");
        let message = format!("{prefix}{}", "x".repeat(big_len - prefix.len()));
        console.core.events().emit(CoreEvent::Log(message));
        if index % 16 == 0 {
            tokio::task::yield_now().await;
        }
    }
    for index in 0..LOG_REPLAY_LIMIT {
        let event = observer.next_event(HEAVY_TIMEOUT).await;
        assert_eq!(event.event.as_deref(), Some("log-message"));
        let value = parse_json_data(&event);
        let text = value.as_str().expect("日志载荷应为字符串");
        assert!(
            text.starts_with(&format!("big-{index}-")),
            "回放日志顺序不符，期望 big-{index}-*"
        );
        assert_eq!(text.len(), big_len);
    }

    // 小接收缓冲 + 不继续读取：连接任务会卡在回放发送上
    let mut lagged = SseClient::connect(
        console.port,
        &format!("/api/events?token={}", console.token),
        &host,
        &[],
        Some(4096),
    )
    .await;
    let event = lagged.next_event(EVENT_TIMEOUT).await;
    expect_status_event(&event, true);
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 通过持续读取的 observer 驱动收集，并确认所有实时日志都已进入事件中心；
    // 此时 lagged 连接未消费事件，超过广播缓冲容量后会收到 Lagged
    let live_count = 300;
    let emitter_core = console.core.clone();
    let emitter = tokio::spawn(async move {
        for index in 0..live_count {
            emitter_core
                .events()
                .emit(CoreEvent::Log(format!("live-{index}")));
            if index % 16 == 0 {
                tokio::task::yield_now().await;
            }
        }
    });
    for index in 0..live_count {
        let event = observer.next_event(HEAVY_TIMEOUT).await;
        expect_log_event(&event, &format!("live-{index}"));
    }
    emitter.await.expect("日志发射任务应正常结束");

    // 恢复读取：先排空回放日志，再收到滞后补发的三条事件
    for index in 0..LOG_REPLAY_LIMIT {
        let event = lagged.next_event(HEAVY_TIMEOUT).await;
        assert_eq!(event.event.as_deref(), Some("log-message"));
        let value = parse_json_data(&event);
        let text = value.as_str().expect("日志载荷应为字符串");
        assert!(
            text.starts_with(&format!("big-{index}-")),
            "阻塞连接回放日志顺序不符，期望 big-{index}-*"
        );
        assert_eq!(text.len(), big_len);
    }

    let notice = lagged.next_event(HEAVY_TIMEOUT).await;
    assert_eq!(
        notice.event.as_deref(),
        Some("log-message"),
        "滞后提示应以日志事件发送: {:?}",
        notice
    );
    let notice_text = parse_json_data(&notice)
        .as_str()
        .expect("滞后提示日志应为字符串")
        .to_string();
    let skipped_text = notice_text
        .strip_prefix("事件流滞后，已丢弃 ")
        .and_then(|rest| rest.strip_suffix(" 条事件"))
        .unwrap_or_else(|| panic!("滞后提示格式不符: {notice_text:?}"));
    let skipped: usize = skipped_text
        .parse()
        .unwrap_or_else(|_| panic!("滞后条数应为数字: {notice_text:?}"));
    assert!(skipped > 0, "应确实丢弃了事件: {notice_text:?}");

    let status = lagged.next_event(HEAVY_TIMEOUT).await;
    expect_status_event(&status, true);
    let refresh = lagged.next_event(HEAVY_TIMEOUT).await;
    expect_device_refresh_event(&refresh);

    // 滞后之后恢复实时流：保留的实时日志从被丢弃条数对应的那条开始
    for index in skipped..live_count {
        let event = lagged.next_event(HEAVY_TIMEOUT).await;
        expect_log_event(&event, &format!("live-{index}"));
    }
}
