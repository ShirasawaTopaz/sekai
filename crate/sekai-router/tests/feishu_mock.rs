//! 飞书对话入口（`feishu.rs`）端到端集成测试（docs/sekai-feishu.md §10）。
//!
//! 全部离线：进程内起两个假服务端（均绑定 `127.0.0.1:0` 临时端口）
//!
//! - **假 HTTP**：`/callback/ws/endpoint`、`/open-apis/auth/v3/tenant_access_token/internal`、
//!   `/open-apis/im/v1/messages`（主动发送）与 `/open-apis/im/v1/messages/{id}/reply`
//!   （回复原消息），并把发送/回复的 `(会话/消息, 文本)` 经 mpsc 交给测试断言；
//! - **假 WS**：完成 RFC 6455 升级（用 [`sekai_router::ws::accept_key`] 算
//!   `Sec-WebSocket-Accept`），服务端帧不 mask（7/16 位长度），解析客户端
//!   mask 帧（ack/ping/close），支持推事件、断线与重连。
//!
//! chat 客户端与 Worker 网关均为进程内 mock（风格同 `tests/prompt_ingress.rs`）。
//!
//! 断言用的回复文案是 `feishu.rs` 里的私有常量，这里按设计文档 §5/§6 的
//! 用户可见文本逐字复刻；改动实现文案时本文件需同步。

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use sekai_router::agent::{AgentConfig, ContextPolicy};
use sekai_router::config::{ImageConfig, LinkMode};
use sekai_router::control::CommandRequest;
use sekai_router::feishu::{self, FeishuOptions};
use sekai_router::gateway::{CommandReceipt, GatewayError, GatewayHandle, WorkerGateway};
use sekai_router::json::Json;
use sekai_router::llm::{ChatClient, ChatRequest, ChatResponse, LlmError, Role, ToolCall, Usage};
use sekai_router::pbbp::{Frame, METHOD_DATA};
use sekai_router::prompt_server::PromptCore;
use sekai_router::sha1::base64_encode;
use sekai_router::tools::Policy;
use sekai_router::trace::TraceWriter;
use sekai_router::worker::WorkerInfo;
use sekai_router::ws::accept_key;

// ---------------------------------------------------------------------------
// 回复文案（`feishu.rs` 私有常量，逐字复刻）
// ---------------------------------------------------------------------------

const ACK_TEXT: &str = "正在处理。可回复原请求发送 /status 查看进度，或 /cancel 取消。";
const DENIED_TEXT: &str = "未授权：本机器人未向你开放";
const RATE_TEXT: &str = "请求过于频繁，请稍后再试";
const NON_TEXT_TEXT: &str = "V1 仅支持文本消息";
const USAGE_TEXT: &str = "直接发送请求，或用 /help 查看用法。";
const TOO_LONG_TEXT: &str = "消息过长：请控制在 8192 字节以内";
const IMAGE_DISABLED_TEXT: &str = "当前未启用图片读取功能";
const BUSY_CHAT_TEXT: &str = "此会话已有任务在处理。本次请求未接收，请在上一条结束后重发。";
const CANCEL_OK_TEXT: &str = "已请求取消";
const CANCEL_IDLE_TEXT: &str = "当前没有运行中的任务";

/// mock chat 的最终回答文本。
const ANSWER: &str = "答案";

/// 假图片生成结果（只需 PNG 魔数，供上传/格式嗅探断言）。
const TINY_PNG: &[u8] = b"\x89PNG\r\n\x1a\nsekai-mock-image";
const IMAGE_KEY: &str = "img_test_1";

// ---------------------------------------------------------------------------
// 进程内替身：chat 客户端 / Worker 网关
// ---------------------------------------------------------------------------

/// 固定回答的 chat 客户端；`delay` 非零即「慢聊天」（测忙拒与 /cancel）。
///
/// 所有请求（含 messages/tools）都记录在共享 `requests` 里，供多轮上下文
/// 断言读取；Clone 共享同一日志。
#[derive(Clone)]
struct TestChat {
    delay: Duration,
    requests: Arc<Mutex<Vec<ChatRequest>>>,
}

impl TestChat {
    fn instant() -> Self {
        Self {
            delay: Duration::ZERO,
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn slow() -> Self {
        Self {
            delay: Duration::from_millis(400),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// 共享请求日志（在把 `TestChat` 移交给运行线程前取）。
    fn request_log(&self) -> Arc<Mutex<Vec<ChatRequest>>> {
        Arc::clone(&self.requests)
    }
}

impl ChatClient for TestChat {
    fn chat(&mut self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        self.requests.lock().unwrap().push(request.clone());
        if !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        Ok(ChatResponse {
            model: String::from("test"),
            content: Some(String::from(ANSWER)),
            reasoning_content: None,
            tool_calls: Vec::new(),
            finish_reason: Some(String::from("stop")),
            usage: Usage {
                prompt_tokens: 3,
                completion_tokens: 2,
                total_tokens: 5,
            },
        })
    }
}

/// 可注入 Worker 快照的内存网关（Agent 只做一步文本回答，不会真正派工）。
struct MockGateway {
    workers: Arc<Mutex<Vec<WorkerInfo>>>,
}

impl WorkerGateway for MockGateway {
    fn list_workers(&mut self) -> Vec<WorkerInfo> {
        self.workers.lock().unwrap().clone()
    }

    fn submit(&mut self, _request: CommandRequest) -> Result<CommandReceipt, GatewayError> {
        let (sender, receiver) = mpsc::channel();
        let _ = sender.send(Err(GatewayError::new(
            "worker_offline",
            "测试网关不支持命令",
        )));
        Ok(CommandReceipt::new(receiver, 60_000, "内存"))
    }

    fn wait_ready(&mut self, _timeout_ms: u64) -> Result<(), GatewayError> {
        Ok(())
    }

    fn is_ready(&self) -> bool {
        true
    }
}

fn worker_info(worker_id: &str) -> WorkerInfo {
    WorkerInfo {
        worker_id: String::from(worker_id),
        online: true,
        boot_id: 1,
        firmware: String::from("0.1.0"),
        uptime_ms: 10,
        unix_ms: 1_700_000_000_000,
        tools: vec![String::from("gpio.info")],
        tasks: Vec::new(),
        workers: Vec::new(),
        active_tasks: Vec::new(),
        last_seen_mono_ms: 1,
        hello_seq: 1,
    }
}

fn mock_gateway() -> GatewayHandle {
    let workers = Arc::new(Mutex::new(vec![worker_info("w-1")]));
    Arc::new(Mutex::new(
        Box::new(MockGateway { workers }) as Box<dyn WorkerGateway>
    ))
}

fn agent_config() -> AgentConfig {
    AgentConfig {
        model: String::from("test"),
        max_steps: Some(4),
        ddl_ms: 1_000,
        timeout_ms: Some(3_000),
        temperature: 0.0,
        max_tokens: 256,
        context: ContextPolicy::default(),
    }
}

fn policy() -> Policy {
    Policy {
        allow_write: false,
        tasks: sekai_router::tools::TaskAccess::Deny,
        allow_admin: false,
        worker_filter: None,
        deny_llm_relay: true,
    }
}

// ---------------------------------------------------------------------------
// 事件 JSON 与 pbbp2 帧构造
// ---------------------------------------------------------------------------

/// 构造一条 `im.message.receive_v1` 事件 JSON（形状与 `feishu.rs` 的
/// `event_json` 单测模板一致；`content` 是二次编码的 JSON 字符串）。
fn event_json(
    event_id: &str,
    chat_type: &str,
    chat_id: &str,
    message_id: &str,
    message_type: &str,
    text: &str,
    mentions: &[&str],
) -> Vec<u8> {
    let content = if message_type == "text" {
        Json::object(vec![("text", Json::string(text))]).to_compact_string()
    } else {
        String::from("{}")
    };
    event_json_full(
        event_id,
        chat_type,
        chat_id,
        message_id,
        message_type,
        &content,
        mentions,
        "",
    )
}

#[allow(clippy::too_many_arguments)]
fn event_json_full(
    event_id: &str,
    chat_type: &str,
    chat_id: &str,
    message_id: &str,
    message_type: &str,
    content: &str,
    mentions: &[&str],
    parent_id: &str,
) -> Vec<u8> {
    let mention_items: Vec<Json> = mentions
        .iter()
        .map(|key| {
            Json::object(vec![
                ("key", Json::string(*key)),
                ("name", Json::string("机器人")),
                (
                    "id",
                    Json::object(vec![("open_id", Json::string("ou_bot"))]),
                ),
            ])
        })
        .collect();
    let root = Json::object(vec![
        ("schema", Json::string("2.0")),
        (
            "header",
            Json::object(vec![
                ("event_id", Json::string(event_id)),
                ("event_type", Json::string("im.message.receive_v1")),
                ("create_time", Json::string("1700000000000")),
                ("token", Json::string("t")),
                ("app_id", Json::string("cli_x")),
                ("tenant_key", Json::string("tk")),
            ]),
        ),
        (
            "event",
            Json::object(vec![
                (
                    "sender",
                    Json::object(vec![
                        (
                            "sender_id",
                            Json::object(vec![
                                ("union_id", Json::string("on_1")),
                                ("user_id", Json::string("u_1")),
                                ("open_id", Json::string("ou_1")),
                            ]),
                        ),
                        ("sender_type", Json::string("user")),
                        ("tenant_key", Json::string("tk")),
                    ]),
                ),
                (
                    "message",
                    Json::object(vec![
                        ("message_id", Json::string(message_id)),
                        ("root_id", Json::string("")),
                        ("parent_id", Json::string(parent_id)),
                        ("create_time", Json::string("1700000000000")),
                        ("chat_id", Json::string(chat_id)),
                        ("chat_type", Json::string(chat_type)),
                        ("message_type", Json::string(message_type)),
                        ("content", Json::string(content)),
                        ("mentions", Json::array(mention_items)),
                    ]),
                ),
            ]),
        ),
    ]);
    root.to_compact_string().into_bytes()
}

fn image_event(
    event_id: &str,
    chat_type: &str,
    chat_id: &str,
    message_id: &str,
    image_key: &str,
) -> Frame {
    let content = Json::object(vec![("image_key", Json::string(image_key))]).to_compact_string();
    data_frame(
        message_id,
        event_json_full(
            event_id,
            chat_type,
            chat_id,
            message_id,
            "image",
            &content,
            &[],
            "",
        ),
        1,
        0,
    )
}

fn post_event(
    event_id: &str,
    chat_id: &str,
    message_id: &str,
    text: &str,
    image_key: &str,
) -> Frame {
    let content = Json::object(vec![
        ("title", Json::string("")),
        (
            "content",
            Json::array(vec![Json::array(vec![
                Json::object(vec![
                    ("tag", Json::string("text")),
                    ("text", Json::string(text)),
                ]),
                Json::object(vec![
                    ("tag", Json::string("img")),
                    ("image_key", Json::string(image_key)),
                ]),
            ])]),
        ),
    ])
    .to_compact_string();
    data_frame(
        message_id,
        event_json_full(
            event_id,
            "p2p",
            chat_id,
            message_id,
            "post",
            &content,
            &[],
            "",
        ),
        1,
        0,
    )
}

fn reply_text_event(
    event_id: &str,
    chat_id: &str,
    message_id: &str,
    parent_id: &str,
    text: &str,
) -> Frame {
    let content = Json::object(vec![("text", Json::string(text))]).to_compact_string();
    data_frame(
        message_id,
        event_json_full(
            event_id,
            "p2p",
            chat_id,
            message_id,
            "text",
            &content,
            &[],
            parent_id,
        ),
        1,
        0,
    )
}

/// 构造一条事件 DATA 帧（`sum`/`seq` 分片头按需附加）。
fn data_frame(message_id: &str, payload: Vec<u8>, sum: u32, seq: u32) -> Frame {
    let mut frame = Frame {
        seq_id: u64::from(seq) + 1,
        log_id: 0,
        service: 0,
        method: METHOD_DATA,
        headers: Vec::new(),
        payload_encoding: Some(String::from("json")),
        payload_type: Some(String::from("event/v2.0")),
        payload,
        log_id_new: None,
    };
    frame.set_header("type", "event");
    frame.set_header("message_id", message_id);
    if sum > 1 {
        frame.set_header("sum", sum.to_string());
        frame.set_header("seq", seq.to_string());
    }
    frame
}

/// 一条完整的 p2p/群聊文本事件帧。
fn text_event(
    event_id: &str,
    chat_type: &str,
    chat_id: &str,
    message_id: &str,
    text: &str,
) -> Frame {
    data_frame(
        message_id,
        event_json(event_id, chat_type, chat_id, message_id, "text", text, &[]),
        1,
        0,
    )
}

// ---------------------------------------------------------------------------
// 假 HTTP 服务端（endpoint / token / 发送 / 回复）
// ---------------------------------------------------------------------------

/// 测试观察到的飞书 REST 行为（mpsc 记录，按发生顺序）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Recorded {
    /// `POST /open-apis/im/v1/messages?receive_id_type=chat_id`（提示/ack）。
    Sent { chat_id: String, text: String },
    /// `POST /open-apis/im/v1/messages/{message_id}/reply`（文本答案）。
    Replied { message_id: String, text: String },
    /// `POST /open-apis/im/v1/messages/{message_id}/reply`（图片消息）。
    RepliedImage {
        message_id: String,
        image_key: String,
    },
    /// `POST /open-apis/im/v1/images`（multipart 上传）。
    UploadedImage {
        content_type: String,
        authorization: String,
        body: Vec<u8>,
    },
    /// `POST /images/generations`（图像生成请求）。
    ImageGenerated {
        model: String,
        prompt: String,
        authorization: String,
    },
    /// `GET /open-apis/im/v1/messages/{id}/resources/{key}?type=image`（图片下载）。
    DownloadedImage {
        message_id: String,
        image_key: String,
        authorization: String,
    },
    /// `GET /open-apis/im/v1/messages/{id}`（引用消息查询）。
    FetchedMessage { message_id: String },
}

fn sent(record: &Recorded) -> Option<(&str, &str)> {
    match record {
        Recorded::Sent { chat_id, text } => Some((chat_id.as_str(), text.as_str())),
        _ => None,
    }
}

fn replied(record: &Recorded) -> Option<(&str, &str)> {
    match record {
        Recorded::Replied { message_id, text } => Some((message_id.as_str(), text.as_str())),
        _ => None,
    }
}

/// 假 HTTP 服务端共享状态。
struct HttpContext {
    /// WS 假服务端端口（拼进 endpoint 响应的连接 URL）。
    ws_port: u16,
    /// endpoint 调用次数（重连断言用）。
    endpoint_count: Arc<AtomicUsize>,
    /// 发送/回复记录出口。
    records: mpsc::Sender<Recorded>,
    /// 置位后 `/images/generations` 返回 HTTP 500 错误。
    image_fail: Arc<AtomicBool>,
    /// 置位后 `/open-apis/im/v1/images` 返回权限错误。
    upload_fail: Arc<AtomicBool>,
    /// 置位后资源下载返回权限错误。
    download_fail: Arc<AtomicBool>,
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

/// 读一个 HTTP/1.1 请求（请求行 + headers + Content-Length body）。
fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, String, Vec<u8>)> {
    let mut raw: Vec<u8> = Vec::new();
    let header_end = loop {
        if let Some(index) = find_header_end(&raw) {
            break index;
        }
        let mut buffer = [0u8; 4096];
        match stream.read(&mut buffer) {
            Ok(0) => return None,
            Ok(read) => raw.extend_from_slice(&buffer[..read]),
            Err(_) => return None,
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_length {
        let mut buffer = [0u8; 4096];
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => body.extend_from_slice(&buffer[..read]),
            Err(_) => break,
        }
    }
    body.truncate(content_length);
    Some((method, path, head, body))
}

/// 从请求头文本取某个 header 的值（大小写不敏感）。
fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// 回 JSON 响应并优雅关闭连接（客户端会一直读到 EOF）。
fn respond_json(stream: &mut TcpStream, body: &str) {
    respond_json_status(stream, 200, body);
}

/// 指定状态码回 JSON 响应。
fn respond_json_status(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = if status == 200 { "OK" } else { "Error" };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
    // 读掉客户端剩余字节直到 EOF：避免 Windows 上未读数据触发 RST 丢掉响应。
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut sink = [0u8; 256];
    loop {
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

/// 回原始字节响应（图片资源下载）。
fn respond_bytes(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let reason = if status == 200 { "OK" } else { "Error" };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut sink = [0u8; 256];
    loop {
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

/// 从请求 body 解析 `{"content":"{\"text\":\"...\"}"}` 里的文本。
fn body_content_text(body: &[u8]) -> Option<String> {
    let root = Json::parse(std::str::from_utf8(body).ok()?).ok()?;
    let content = root.get("content")?.as_str()?;
    let inner = Json::parse(content).ok()?;
    inner
        .get("text")
        .and_then(|value| value.as_str())
        .map(str::to_string)
}

/// 回复端点路径 → message_id（`/open-apis/im/v1/messages/{id}/reply`）。
fn reply_message_id(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/open-apis/im/v1/messages/")?;
    let (message_id, tail) = rest.split_once('/')?;
    (tail == "reply" && !message_id.is_empty()).then_some(message_id)
}

/// 图片资源下载路径 → (message_id, image_key)。
fn resource_download_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/open-apis/im/v1/messages/")?;
    let rest = rest.strip_suffix("?type=image")?;
    let (message_id, image_key) = rest.split_once("/resources/")?;
    (!message_id.is_empty() && !image_key.is_empty()).then_some((message_id, image_key))
}

fn handle_http(mut stream: TcpStream, context: Arc<HttpContext>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let Some((_method, path, headers, body)) = read_http_request(&mut stream) else {
        return;
    };
    if path == "/callback/ws/endpoint" {
        context.endpoint_count.fetch_add(1, Ordering::SeqCst);
        let response = format!(
            r#"{{"code":0,"data":{{"URL":"ws://127.0.0.1:{}/ws?device_id=d1&service_id=s1","ClientConfig":{{"ReconnectCount":-1,"ReconnectInterval":1,"ReconnectNonce":0,"PingInterval":120}}}}}}"#,
            context.ws_port
        );
        respond_json(&mut stream, &response);
        return;
    }
    if path == "/open-apis/auth/v3/tenant_access_token/internal" {
        respond_json(
            &mut stream,
            r#"{"code":0,"tenant_access_token":"t-test","expire_in":7200}"#,
        );
        return;
    }
    if path == "/images/generations" {
        assert_eq!(_method, "POST");
        let parsed = Json::parse(std::str::from_utf8(&body).unwrap_or_default()).ok();
        let model = parsed
            .as_ref()
            .and_then(|root| root.get("model"))
            .and_then(Json::as_str)
            .unwrap_or_default();
        let prompt = parsed
            .as_ref()
            .and_then(|root| root.get("prompt"))
            .and_then(Json::as_str)
            .unwrap_or_default();
        let authorization = header_value(&headers, "authorization").unwrap_or_default();
        let _ = context.records.send(Recorded::ImageGenerated {
            model: String::from(model),
            prompt: String::from(prompt),
            authorization: String::from(authorization),
        });
        if context.image_fail.load(Ordering::SeqCst) {
            respond_json_status(&mut stream, 500, r#"{"error":{"message":"provider down"}}"#);
        } else {
            let response = format!(
                r#"{{"created":1700000000,"data":[{{"b64_json":"{}"}}]}}"#,
                base64_encode(TINY_PNG)
            );
            respond_json(&mut stream, &response);
        }
        return;
    }
    if path == "/open-apis/im/v1/images" {
        assert_eq!(_method, "POST");
        let content_type = header_value(&headers, "content-type").unwrap_or_default();
        let authorization = header_value(&headers, "authorization").unwrap_or_default();
        let _ = context.records.send(Recorded::UploadedImage {
            content_type: String::from(content_type),
            authorization: String::from(authorization),
            body: body.clone(),
        });
        if context.upload_fail.load(Ordering::SeqCst) {
            respond_json_status(&mut stream, 403, r#"{"code":193002,"msg":"no permission"}"#);
        } else {
            let response = format!(r#"{{"code":0,"data":{{"image_key":"{}"}}}}"#, IMAGE_KEY);
            respond_json(&mut stream, &response);
        }
        return;
    }
    if path.starts_with("/open-apis/calendar/v4/calendars/cal-test/events?") {
        assert_eq!(_method, "POST");
        assert!(path.contains("idempotency_key="));
        let _ = context.records.send(Recorded::Sent {
            chat_id: String::from("__calendar_api__"),
            text: String::from_utf8(body).unwrap(),
        });
        respond_json(
            &mut stream,
            r#"{"code":0,"data":{"event":{"event_id":"event-test","app_link":"https://example.test/calendar/event-test"}}}"#,
        );
        return;
    }
    if let Some((message_id, image_key)) = resource_download_path(&path) {
        assert_eq!(_method, "GET");
        let authorization = header_value(&headers, "authorization").unwrap_or_default();
        let _ = context.records.send(Recorded::DownloadedImage {
            message_id: String::from(message_id),
            image_key: String::from(image_key),
            authorization: String::from(authorization),
        });
        if context.download_fail.load(Ordering::SeqCst) {
            respond_json_status(
                &mut stream,
                403,
                r#"{"code":99991672,"msg":"no permission"}"#,
            );
        } else {
            respond_bytes(&mut stream, 200, "image/png", TINY_PNG);
        }
        return;
    }
    if _method == "GET"
        && let Some(rest) = path.strip_prefix("/open-apis/im/v1/messages/")
        && !rest.contains('/')
    {
        let message_id = String::from(rest);
        let _ = context.records.send(Recorded::FetchedMessage {
            message_id: message_id.clone(),
        });
        let response = if message_id == "om-parent-img" {
            r#"{"code":0,"data":{"items":[{"message_id":"om-parent-img","msg_type":"image","body":{"content":"{\"image_key\":\"img_parent_1\"}"}}]}}"#
        } else {
            r#"{"code":0,"data":{"items":[]}}"#
        };
        respond_json(&mut stream, response);
        return;
    }
    if let Some(message_id) = reply_message_id(&path) {
        let parsed = Json::parse(std::str::from_utf8(&body).unwrap_or_default()).ok();
        let is_image = parsed
            .as_ref()
            .and_then(|root| root.get("msg_type"))
            .and_then(Json::as_str)
            == Some("image");
        if is_image {
            let image_key = parsed
                .as_ref()
                .and_then(|root| root.get("content"))
                .and_then(Json::as_str)
                .and_then(|content| Json::parse(content).ok())
                .and_then(|inner| {
                    inner
                        .get("image_key")
                        .and_then(Json::as_str)
                        .map(str::to_string)
                });
            if let Some(image_key) = image_key {
                let _ = context.records.send(Recorded::RepliedImage {
                    message_id: String::from(message_id),
                    image_key,
                });
            }
        } else if let Some(text) = body_content_text(&body) {
            let _ = context.records.send(Recorded::Replied {
                message_id: String::from(message_id),
                text,
            });
        }
        let response = if message_id == "om-undelivered" {
            r#"{"code":230001,"msg":"failed to send"}"#
        } else {
            r#"{"code":0,"data":{}}"#
        };
        respond_json(&mut stream, response);
        return;
    }
    if path.starts_with("/open-apis/im/v1/messages") {
        let parsed = Json::parse(std::str::from_utf8(&body).unwrap_or_default()).ok();
        let chat_id = parsed
            .as_ref()
            .and_then(|root| root.get("receive_id"))
            .and_then(|value| value.as_str());
        if let (Some(chat_id), Some(text)) = (chat_id, body_content_text(&body)) {
            let _ = context.records.send(Recorded::Sent {
                chat_id: String::from(chat_id),
                text,
            });
        }
        respond_json(&mut stream, r#"{"code":0,"data":{}}"#);
        return;
    }
    respond_json(&mut stream, r#"{"code":0,"data":{}}"#);
}

fn http_loop(listener: TcpListener, context: Arc<HttpContext>, stop: Arc<AtomicBool>) {
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let context = Arc::clone(&context);
                thread::spawn(move || handle_http(stream, context));
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return,
        }
    }
}

// ---------------------------------------------------------------------------
// 假 WS 服务端（握手 + 推事件 + 收 ack + 断线重连）
// ---------------------------------------------------------------------------

/// 假 WS 服务端共享状态。
struct WsContext {
    /// 当前连接的服务端写半（测试线程推事件用；断线后为 None）。
    writer: Arc<Mutex<Option<TcpStream>>>,
    /// 已完成的 WS 握手次数（重连断言用）。
    accept_count: Arc<AtomicUsize>,
    /// 收到的 ack 帧数（payload `{"code":200}`）。
    ack_count: Arc<AtomicUsize>,
}

/// 完成 WS 握手：读 HTTP 升级请求 → 用 `Sec-WebSocket-Key` 算 Accept → 回 101。
fn ws_handshake(stream: &mut TcpStream, stop: &AtomicBool) -> bool {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut raw: Vec<u8> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        if find_header_end(&raw).is_some() {
            break;
        }
        if raw.len() > 64 * 1024 || Instant::now() >= deadline {
            return false;
        }
        let mut buffer = [0u8; 1024];
        match stream.read(&mut buffer) {
            Ok(0) => return false,
            Ok(read) => raw.extend_from_slice(&buffer[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return false,
        }
    }
    let head = String::from_utf8_lossy(&raw).to_string();
    let Some(key) = head.split("\r\n").find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("sec-websocket-key")
            .then(|| value.trim().to_string())
    }) else {
        return false;
    };
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept_key(&key)
    );
    stream.write_all(response.as_bytes()).is_ok() && stream.flush().is_ok()
}

/// 客户端 → 服务端帧解析结果。
enum ClientFrame {
    /// 帧还不完整，等更多字节。
    Incomplete,
    /// 协议非法（应断开）。
    Bad,
    /// 完整帧。
    Frame {
        opcode: u8,
        payload: Vec<u8>,
        consumed: usize,
    },
}

/// 解析一条客户端帧（RFC 6455 客户端帧必须 mask，读 4 字节 mask key 解掩）。
fn parse_client_frame(bytes: &[u8]) -> ClientFrame {
    if bytes.len() < 2 {
        return ClientFrame::Incomplete;
    }
    let opcode = bytes[0] & 0x0F;
    if bytes[1] & 0x80 == 0 {
        return ClientFrame::Bad;
    }
    let (header_len, payload_len) = match bytes[1] & 0x7F {
        126 => {
            if bytes.len() < 4 {
                return ClientFrame::Incomplete;
            }
            (4, u16::from_be_bytes([bytes[2], bytes[3]]) as usize)
        }
        127 => {
            if bytes.len() < 10 {
                return ClientFrame::Incomplete;
            }
            let mut raw = [0u8; 8];
            raw.copy_from_slice(&bytes[2..10]);
            (10, u64::from_be_bytes(raw) as usize)
        }
        marker => (2, marker as usize),
    };
    let total = header_len + 4 + payload_len;
    if bytes.len() < total {
        return ClientFrame::Incomplete;
    }
    let mask = &bytes[header_len..header_len + 4];
    let payload = bytes[header_len + 4..total]
        .iter()
        .enumerate()
        .map(|(index, byte)| byte ^ mask[index % 4])
        .collect();
    ClientFrame::Frame {
        opcode,
        payload,
        consumed: total,
    }
}

/// 读客户端帧直到连接关闭/停止：ack（0x2）计数，ping/close 忽略。
fn ws_read_loop(stream: &mut TcpStream, context: &WsContext, stop: &AtomicBool) {
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        loop {
            match parse_client_frame(&buffer) {
                ClientFrame::Incomplete => break,
                ClientFrame::Bad => return,
                ClientFrame::Frame {
                    opcode,
                    payload,
                    consumed,
                } => {
                    buffer.drain(..consumed);
                    if opcode == 0x2
                        && let Ok(frame) = Frame::decode(&payload)
                        && frame.payload == br#"{"code":200}"#
                    {
                        context.ack_count.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return,
        }
    }
}

fn ws_loop(listener: TcpListener, context: Arc<WsContext>, stop: Arc<AtomicBool>) {
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                if !ws_handshake(&mut stream, &stop) {
                    continue;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                let writer = stream.try_clone().ok();
                *context
                    .writer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = writer;
                context.accept_count.fetch_add(1, Ordering::SeqCst);
                ws_read_loop(&mut stream, &context, &stop);
                *context
                    .writer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return,
        }
    }
}

// ---------------------------------------------------------------------------
// MockFeishu：两个假服务端 + 记录通道
// ---------------------------------------------------------------------------

struct MockFeishu {
    /// 假 HTTP 服务端地址（拼 `FeishuOptions.domain`）。
    domain: String,
    stop: Arc<AtomicBool>,
    writer: Arc<Mutex<Option<TcpStream>>>,
    accept_count: Arc<AtomicUsize>,
    endpoint_count: Arc<AtomicUsize>,
    ack_count: Arc<AtomicUsize>,
    image_fail: Arc<AtomicBool>,
    upload_fail: Arc<AtomicBool>,
    download_fail: Arc<AtomicBool>,
    records: mpsc::Receiver<Recorded>,
    /// 保持记录通道发送端存活（否则接收端可能看到 Disconnected）。
    #[allow(dead_code)]
    keepalive: mpsc::Sender<Recorded>,
    http_thread: Option<thread::JoinHandle<()>>,
    ws_thread: Option<thread::JoinHandle<()>>,
}

impl MockFeishu {
    fn start() -> Self {
        let http_listener = TcpListener::bind("127.0.0.1:0").expect("绑定假 HTTP 端口");
        http_listener
            .set_nonblocking(true)
            .expect("假 HTTP listener 设为非阻塞");
        let ws_listener = TcpListener::bind("127.0.0.1:0").expect("绑定假 WS 端口");
        ws_listener
            .set_nonblocking(true)
            .expect("假 WS listener 设为非阻塞");
        let http_port = http_listener.local_addr().expect("假 HTTP 地址").port();
        let ws_port = ws_listener.local_addr().expect("假 WS 地址").port();
        let stop = Arc::new(AtomicBool::new(false));
        let (records_tx, records_rx) = mpsc::channel();
        let endpoint_count = Arc::new(AtomicUsize::new(0));
        let accept_count = Arc::new(AtomicUsize::new(0));
        let ack_count = Arc::new(AtomicUsize::new(0));
        let image_fail = Arc::new(AtomicBool::new(false));
        let upload_fail = Arc::new(AtomicBool::new(false));
        let download_fail = Arc::new(AtomicBool::new(false));
        let writer: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));

        let http_context = Arc::new(HttpContext {
            ws_port,
            endpoint_count: Arc::clone(&endpoint_count),
            records: records_tx.clone(),
            image_fail: Arc::clone(&image_fail),
            upload_fail: Arc::clone(&upload_fail),
            download_fail: Arc::clone(&download_fail),
        });
        let http_thread = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || http_loop(http_listener, http_context, stop))
        };
        let ws_context = Arc::new(WsContext {
            writer: Arc::clone(&writer),
            accept_count: Arc::clone(&accept_count),
            ack_count: Arc::clone(&ack_count),
        });
        let ws_thread = {
            let stop = Arc::clone(&stop);
            thread::spawn(move || ws_loop(ws_listener, ws_context, stop))
        };

        Self {
            domain: format!("http://127.0.0.1:{http_port}"),
            stop,
            writer,
            accept_count,
            endpoint_count,
            ack_count,
            image_fail,
            upload_fail,
            download_fail,
            records: records_rx,
            keepalive: records_tx,
            http_thread: Some(http_thread),
            ws_thread: Some(ws_thread),
        }
    }

    /// 等待第 `count` 次 WS 握手完成（含重连后的新连接）。
    fn wait_connected(&self, count: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.accept_count.load(Ordering::SeqCst) < count {
            assert!(
                Instant::now() < deadline,
                "等待第 {count} 个假 WS 连接超时（当前 {}）",
                self.accept_count.load(Ordering::SeqCst)
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// 等待收到 `count` 个 ack 帧。
    fn wait_ack(&self, count: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.ack_count.load(Ordering::SeqCst) < count {
            assert!(
                Instant::now() < deadline,
                "等待第 {count} 个 ack 帧超时（当前 {}）",
                self.ack_count.load(Ordering::SeqCst)
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn endpoint_calls(&self) -> usize {
        self.endpoint_count.load(Ordering::SeqCst)
    }

    fn ack_frames(&self) -> usize {
        self.ack_count.load(Ordering::SeqCst)
    }

    /// 让 `/images/generations` 返回 HTTP 500（模拟图像服务失败）。
    fn fail_image_generation(&self) {
        self.image_fail.store(true, Ordering::SeqCst);
    }

    /// 让 `/open-apis/im/v1/images` 返回权限错误（模拟上传失败）。
    fn fail_image_upload(&self) {
        self.upload_fail.store(true, Ordering::SeqCst);
    }

    /// 让消息资源下载返回权限错误（模拟图片读取失败）。
    fn fail_image_download(&self) {
        self.download_fail.store(true, Ordering::SeqCst);
    }

    /// 推一条 pbbp2 事件帧（编码后作为一条 WS 二进制消息）。
    fn push_event(&self, frame: Frame) {
        self.send_raw_payload(frame.encode());
    }

    /// 把一段原始字节作为一条 WS 二进制消息推给客户端。
    fn send_raw_payload(&self, payload: Vec<u8>) {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(stream) = writer.as_mut() else {
            panic!("假 WS 尚未建立连接，无法推事件");
        };
        let mut frame = Vec::with_capacity(payload.len() + 10);
        frame.push(0x80 | 0x2);
        if payload.len() <= 125 {
            frame.push(payload.len() as u8);
        } else if payload.len() <= usize::from(u16::MAX) {
            frame.push(126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&payload);
        stream.write_all(&frame).expect("写假 WS 帧");
        stream.flush().expect("刷新假 WS 帧");
    }

    /// 模拟断线：关掉当前连接（客户端应走重连）。
    fn disconnect(&self) {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(stream) = writer.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    /// 取一条记录（严格顺序；超时 panic）。
    fn next_record(&self, timeout: Duration) -> Recorded {
        self.records
            .recv_timeout(timeout)
            .unwrap_or_else(|error| panic!("等待飞书记录超时（{timeout:?}）：{error}"))
    }

    /// 在 `timeout` 内等待满足谓词的记录；不满足的记录丢弃并记录在报错里。
    fn wait_record(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&Recorded) -> bool,
        what: &str,
    ) -> Recorded {
        let deadline = Instant::now() + timeout;
        let mut skipped: Vec<Recorded> = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("等待 {what} 超时（{timeout:?}）；期间收到其它记录：{skipped:?}");
            }
            match self.records.recv_timeout(remaining) {
                Ok(record) => {
                    if predicate(&record) {
                        return record;
                    }
                    skipped.push(record);
                }
                Err(RecvTimeoutError::Timeout) => {
                    panic!("等待 {what} 超时（{timeout:?}）；期间收到其它记录：{skipped:?}");
                }
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("等待 {what} 时记录通道意外断开");
                }
            }
        }
    }

    /// 断言在 `wait` 内没有任何新的飞书记录。
    fn assert_no_record(&self, wait: Duration) {
        match self.records.recv_timeout(wait) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(record) => panic!("不应再收到飞书记录，实际收到：{record:?}"),
            Err(RecvTimeoutError::Disconnected) => panic!("记录通道意外断开"),
        }
    }

    /// 等一条「发送到 `chat_id` 且文本等于 `text`」的提示。
    fn expect_sent(&self, chat_id: &str, text: &str, timeout: Duration) {
        let what = format!("发送到 {chat_id} 的提示 {text:?}");
        self.wait_record(
            timeout,
            |record| sent(record) == Some((chat_id, text)),
            &what,
        );
    }

    fn expect_replied_containing(
        &self,
        message_id: &str,
        needle: &str,
        timeout: Duration,
    ) -> String {
        let what = format!("回复 {message_id} 且包含 {needle:?} 的提示");
        let record = self.wait_record(
            timeout,
            |record| {
                replied(record).is_some_and(|(id, text)| id == message_id && text.contains(needle))
            },
            &what,
        );
        match record {
            Recorded::Replied { text, .. } => text,
            other => unreachable!("谓词只接受 Replied：{other:?}"),
        }
    }

    /// 等一条「回复 `message_id` 且文本等于 `text`」的答案。
    fn expect_replied(&self, message_id: &str, text: &str, timeout: Duration) {
        let what = format!("回复 {message_id} 的答案 {text:?}");
        self.wait_record(
            timeout,
            |record| replied(record) == Some((message_id, text)),
            &what,
        );
    }
}

impl Drop for MockFeishu {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        {
            let mut writer = self
                .writer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(stream) = writer.take() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        if let Some(handle) = self.http_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.ws_thread.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// feishu::run 线程句柄与测试脚手架
// ---------------------------------------------------------------------------

/// 一条跑在独立线程里的 `feishu::run`；Drop 时置停止标志并 join。
struct FeishuHandle {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<i32>>,
}

impl FeishuHandle {
    /// 以给定 chat/网关起 `feishu::run`（gateway 同时注入 PromptCore，供
    /// `run_prompt` 查 Worker 快照，并用于 `/status` 的在线列表）。
    fn start<C: ChatClient + Clone + Send + 'static>(chat: C, options: FeishuOptions) -> Self {
        Self::start_with_policy(chat, options, policy()).0
    }

    fn start_with_policy<C: ChatClient + Clone + Send + 'static>(
        chat: C,
        options: FeishuOptions,
        policy: Policy,
    ) -> (Self, Arc<PromptCore<C>>) {
        Self::start_with_ingress(chat, options, policy, |_| {})
    }

    fn start_with_ingress<C: ChatClient + Clone + Send + 'static>(
        chat: C,
        options: FeishuOptions,
        policy: Policy,
        start_ingress: impl FnOnce(Arc<PromptCore<C>>) + Send + 'static,
    ) -> (Self, Arc<PromptCore<C>>) {
        let core = Arc::new(PromptCore::new(
            chat,
            policy,
            agent_config(),
            TraceWriter::disabled(),
        ));
        let gateway = mock_gateway();
        core.set_gateway(Some(Arc::clone(&gateway)));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_core = Arc::clone(&core);
        let thread = thread::spawn(move || {
            feishu::run_with_ingress(thread_core, gateway, options, thread_stop, start_ingress)
        });
        (
            Self {
                stop,
                thread: Some(thread),
            },
            core,
        )
    }

    /// 置停止标志并等待退出，返回 `feishu::run` 的退出码。
    fn stop(mut self) -> i32 {
        self.stop.store(true, Ordering::SeqCst);
        let handle = self.thread.take().expect("飞书线程已取出");
        handle.join().expect("飞书线程 panic")
    }
}

impl Drop for FeishuHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// 基础运行参数：临时 HTTP 端口 + 默认 allowlist 空 + ack 开。
fn feishu_options(mock: &MockFeishu) -> FeishuOptions {
    FeishuOptions {
        app_id: String::from("cli_test"),
        app_secret: String::from("secret"),
        domain: mock.domain.clone(),
        allow_users: Vec::new(),
        allow_chats: Vec::new(),
        task_admin: None,
        reminder_file: None,
        ack: true,
        max_steps: Some(4),
        context_turns: 8,
        image_input: false,
        link: LinkMode::Tcp,
        http_timeout: Duration::from_secs(3),
        image: None,
    }
}

/// 起一个「放行 ou_1」的 feishu 线程并等长连接就绪。
fn start_allowed(mock: &MockFeishu, chat: TestChat) -> FeishuHandle {
    let mut options = feishu_options(mock);
    options.allow_users = vec![String::from("ou_1")];
    let handle = FeishuHandle::start(chat, options);
    mock.wait_connected(1, Duration::from_secs(3));
    handle
}

/// 已启用入站图片读取的飞书运行参数（关闭 ack 以便断言直接回复）。
fn image_input_options(mock: &MockFeishu) -> FeishuOptions {
    let mut options = feishu_options(mock);
    options.allow_users = vec![String::from("ou_1")];
    options.image_input = true;
    options.ack = false;
    options
}

#[test]
fn private_reminders_restore_and_deliver_once() {
    let dir = std::env::temp_dir().join(format!(
        "sekai-feishu-reminders-{}-{:?}",
        std::process::id(),
        thread::current().id()
    ));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("reminders.json");
    let configure = |mock: &MockFeishu| {
        let mut options = feishu_options(mock);
        options.app_id = "cli_x".into();
        options.allow_users = vec!["ou_1".into()];
        options.reminder_file = Some(path.clone());
        options
    };
    let command = |mock: &MockFeishu, id: &str, chat_type: &str, text: &str| {
        let mentions: &[&str] = if chat_type == "group" {
            &["@_bot"]
        } else {
            &[]
        };
        let payload = event_json(id, chat_type, "oc_1", id, "text", text, mentions);
        mock.push_event(data_frame(id, payload, 1, 0));
        match mock.next_record(Duration::from_secs(3)) {
            Recorded::Replied { message_id, text } if message_id == id => text,
            other => panic!("expected reminder reply, got {other:?}"),
        }
    };

    let mock = MockFeishu::start();
    let chat = TestChat::instant();
    let requests = chat.request_log();
    let handle = FeishuHandle::start(chat, configure(&mock));
    mock.wait_connected(1, Duration::from_secs(3));
    assert!(command(&mock, "group", "group", "@_bot /remind 10m 提醒").contains("请在机器人私聊"));
    assert!(!path.exists());
    assert!(command(&mock, "keep", "p2p", "10 分钟后提醒我准备评审").contains("#1"));
    assert!(command(&mock, "drop", "p2p", "/remind 10m 取消这条").contains("#2"));
    assert!(command(&mock, "cancel", "p2p", "/remind cancel 2").contains("已取消"));
    assert!(command(&mock, "move", "p2p", "/remind move 1 2099-12-01 14:00").contains("#1"));
    let list = command(&mock, "list", "p2p", "/remind list");
    assert!(list.contains("准备评审"));
    assert!(list.contains("2099-12-01 14:00"));
    assert!(!list.contains("取消这条"));
    assert!(requests.lock().unwrap().is_empty());
    assert_eq!(handle.stop(), 0);
    drop(mock);

    // Simulate both deadlines passing while Router was stopped.
    let mut saved = Json::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mut entries = saved.get("reminders").unwrap().as_array().unwrap().to_vec();
    for entry in &mut entries {
        entry.set("at", Json::num(1_796_104_800 - 365 * 86_400));
    }
    saved.set("reminders", Json::array(entries));
    std::fs::write(&path, saved.to_compact_string()).unwrap();
    let mock = MockFeishu::start();
    let handle = FeishuHandle::start(TestChat::instant(), configure(&mock));
    mock.wait_connected(1, Duration::from_secs(3));
    mock.wait_record(
        Duration::from_secs(3),
        |record| {
            matches!(record, Recorded::Sent {chat_id, text}
            if chat_id == "oc_1" && text.contains("日程提醒") && text.contains("准备评审"))
        },
        "persisted reminder",
    );
    mock.assert_no_record(Duration::from_millis(1100));
    assert_eq!(handle.stop(), 0);
    drop(mock);

    let mock = MockFeishu::start();
    let handle = FeishuHandle::start(TestChat::instant(), configure(&mock));
    mock.wait_connected(1, Duration::from_secs(3));
    assert!(command(&mock, "check", "p2p", "/remind list").contains("当前没有待发送提醒"));
    mock.assert_no_record(Duration::from_millis(1100));
    assert_eq!(handle.stop(), 0);
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_dir(&dir).unwrap();
}

#[test]
fn task_admin_persists_grants_and_rejects_replays() {
    let dir = std::env::temp_dir().join(format!(
        "sekai-feishu-task-{}-{:?}",
        std::process::id(),
        thread::current().id()
    ));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("policy.json");
    let configure = |mock: &MockFeishu| {
        let mut options = feishu_options(mock);
        options.app_id = "cli_x".into();
        options.allow_users = vec!["ou_1".into()];
        options.task_admin = Some(sekai_router::config::FeishuTaskAdminConfig {
            open_ids: vec!["ou_1".into()],
            policy_file: path.clone(),
        });
        options
    };
    let base = Policy {
        tasks: sekai_router::tools::TaskAccess::from_names(["static-task"]),
        ..policy()
    };
    let command = |mock: &MockFeishu, id: &str, chat: &str, message_id: &str, text: &str| {
        let payload = event_json(id, chat, "oc_1", message_id, "text", text, &["@_bot"]);
        mock.push_event(data_frame(id, payload, 1, 0));
        match mock.next_record(Duration::from_secs(3)) {
            Recorded::Sent { text, .. } => text,
            other => panic!("expected management reply, got {other:?}"),
        }
    };

    let mock = MockFeishu::start();
    let (handle, core) =
        FeishuHandle::start_with_policy(TestChat::instant(), configure(&mock), base.clone());
    mock.wait_connected(1, Duration::from_secs(3));
    assert!(command(&mock, "e1", "group", "om_group", "@_bot /task grant echo").contains("未授权"));
    for (index, (field, replacement)) in [
        (r#""chat_type":"p2p","#, ""),
        (r#""sender_type":"user""#, r#""sender_type":"app""#),
        (r#""user_id":"u_1","open_id":"ou_1""#, r#""user_id":"ou_1""#),
        (r#""app_id":"cli_x""#, r#""app_id":"cli_other""#),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("e-denied-{index}");
        let payload = event_json(&id, "p2p", "oc_1", &id, "text", "/task grant echo", &[]);
        let payload = String::from_utf8(payload).unwrap();
        assert!(payload.contains(field));
        mock.push_event(data_frame(
            &id,
            payload.replace(field, replacement).into_bytes(),
            1,
            0,
        ));
        assert!(
            matches!(mock.next_record(Duration::from_secs(3)), Recorded::Sent {text, ..} if text.contains("未授权"))
        );
    }
    assert!(!path.exists());
    assert!(command(&mock, "e2", "p2p", "om_grant", "/task grant echo").contains("已添加"));
    assert!(core.policy().tasks.allows("echo"));
    assert!(command(&mock, "e3", "p2p", "om_list", "/task list").contains("echo [D]"));
    assert_eq!(handle.stop(), 0);
    drop(mock);

    let mock = MockFeishu::start();
    let (addr_tx, addr_rx) = mpsc::channel();
    let chat = TestChat::instant();
    let requests = chat.request_log();
    let (handle, core) =
        FeishuHandle::start_with_ingress(chat, configure(&mock), base, move |core| {
            assert!(
                core.policy().tasks.allows("echo"),
                "restore occurs before ingress startup"
            );
            let addr = sekai_router::prompt_server::start_ingress_with(
                core,
                "127.0.0.1:0",
                Default::default(),
            )
            .unwrap();
            addr_tx.send(addr).unwrap();
        });
    let addr = addr_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let ingress_summary = || {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        writeln!(
            stream,
            r#"{{"id":1,"method":"prompt","params":{{"text":"状态"}}}}"#
        )
        .unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert_eq!(
            Json::parse(response.lines().next().unwrap())
                .unwrap()
                .get("ok")
                .and_then(Json::as_bool),
            Some(true)
        );
        requests.lock().unwrap().last().unwrap().messages[0]
            .content
            .clone()
            .unwrap()
    };
    mock.wait_connected(1, Duration::from_secs(3));
    assert!(core.policy().tasks.allows("echo"));
    assert!(ingress_summary().contains("Task：只允许 echo、static-task"));
    let reply = command(&mock, "e4", "p2p", "om_revoke", "/task revoke echo");
    assert!(reply.contains("已撤销"));
    assert!(!reply.contains("启动授权仍有效"));
    assert!(ingress_summary().contains("Task：只允许 static-task"));
    assert!(command(&mock, "e5", "p2p", "om_grant", "/task grant echo").contains("已处理"));
    assert!(!core.policy().tasks.allows("echo"));
    assert!(
        command(&mock, "e6", "p2p", "om_static", "/task revoke static-task")
            .contains("启动授权仍有效")
    );
    assert!(core.policy().tasks.allows("static-task"));

    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(command(&mock, "e7", "p2p", "om_failure", "/task grant echo").contains("保存失败"));
    assert!(!core.policy().tasks.allows("echo"));
    assert_eq!(handle.stop(), 0);
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(
        &path,
        r#"{"version":1,"app_id":"cli_other","allowed_tasks":["echo"],"applied_message_ids":[]}"#,
    )
    .unwrap();
    drop(mock);
    let mock = MockFeishu::start();
    let (handle, core) = FeishuHandle::start_with_policy(
        TestChat::instant(),
        configure(&mock),
        Policy {
            tasks: sekai_router::tools::TaskAccess::from_names(["static-task"]),
            ..policy()
        },
    );
    mock.wait_connected(1, Duration::from_secs(3));
    assert!(!core.policy().tasks.allows("echo"));
    assert!(core.policy().tasks.allows("static-task"));
    assert!(command(&mock, "e8", "p2p", "om_disabled", "/task grant echo").contains("未启用"));
    assert_eq!(handle.stop(), 0);
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

/// 每次消息处理结束（回复 HTTP 已完成）后让出一点时间，等运行线程把
/// per-chat 在途标记移除，避免下一条消息被误判为「上一条还在处理中」。
fn wait_chat_idle() {
    thread::sleep(Duration::from_millis(20));
}

/// Proves the entire WS -> allowlist -> Agent -> REST -> reply path works
/// without any discovered Worker, using the same token client as IM replies.
#[derive(Clone)]
struct CalendarChat;
impl ChatClient for CalendarChat {
    fn chat(&mut self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        assert!(
            request
                .tools
                .iter()
                .any(|tool| tool.name == "feishu_event_create")
        );
        assert!(
            !request
                .tools
                .iter()
                .any(|tool| tool.name == "generate_image"),
            "未配置图像生成时不应注入 generate_image"
        );
        let system = request.messages[0].content.as_deref().unwrap_or_default();
        assert!(
            !system.contains("图片生成（飞书画图）"),
            "未配置图像生成时不应追加绘图提示：{system}"
        );
        let tool_result = request
            .messages
            .iter()
            .find(|message| message.role == Role::Tool);
        let calls = if let Some(message) = tool_result {
            let json = Json::parse(message.content.as_ref().unwrap()).unwrap();
            assert_eq!(json.get("ok").and_then(Json::as_bool), Some(true));
            assert!(json.to_compact_string().contains("event-test"));
            Vec::new()
        } else {
            vec![ToolCall {
                id: String::from("calendar-call"),
                name: String::from("feishu_event_create"),
                arguments: String::from(
                    r#"{"calendar_id":"cal-test","summary":"周会","start_time":{"timestamp":"1800000000","timezone":"Asia/Shanghai"},"end_time":{"timestamp":"1800003600","timezone":"Asia/Shanghai"},"idempotency_key":"sekai-ws-create-event-000000000001"}"#,
                ),
            }]
        };
        Ok(ChatResponse {
            model: String::from("test"),
            content: Some(String::from("已创建 event-test")),
            reasoning_content: None,
            tool_calls: calls,
            finish_reason: None,
            usage: Usage::default(),
        })
    }
}

#[test]
fn creates_calendar_event_over_rest_without_online_worker() {
    let mock = MockFeishu::start();
    let mut options = feishu_options(&mock);
    options.allow_users = vec![String::from("ou_1")];
    let core = Arc::new(PromptCore::new(
        CalendarChat,
        Policy {
            allow_write: true,
            ..policy()
        },
        agent_config(),
        TraceWriter::disabled(),
    ));
    let gateway: GatewayHandle = Arc::new(Mutex::new(Box::new(MockGateway {
        workers: Arc::new(Mutex::new(Vec::new())),
    })));
    core.set_gateway(Some(gateway.clone()));
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let handle = FeishuHandle {
        stop,
        thread: Some(thread::spawn(move || {
            feishu::run(core, gateway, options, thread_stop)
        })),
    };
    mock.wait_connected(1, Duration::from_secs(3));
    mock.push_event(text_event(
        "ev-calendar",
        "p2p",
        "oc_1",
        "om-calendar",
        "创建周会",
    ));
    let record = mock.wait_record(
        Duration::from_secs(3),
        |record| {
            sent(record)
                .map(|(id, _)| id == "__calendar_api__")
                .unwrap_or(false)
        },
        "创建日程的 HTTP 请求",
    );
    let body = Json::parse(sent(&record).unwrap().1).unwrap();
    assert_eq!(body.get("summary").and_then(Json::as_str), Some("周会"));
    mock.expect_replied("om-calendar", "已创建 event-test", Duration::from_secs(3));
    assert_eq!(handle.stop(), 0);
}

// ---------------------------------------------------------------------------
// 测试 1：空 allowlist → 未授权提示，每 chat 60s 只回一次
// ---------------------------------------------------------------------------

#[test]
fn unauthorized_message_denied_once_per_minute() {
    let mock = MockFeishu::start();
    let options = feishu_options(&mock); // allow_users / allow_chats 均为空
    let handle = FeishuHandle::start(TestChat::instant(), options);
    mock.wait_connected(1, Duration::from_secs(3));

    mock.push_event(text_event("ev-1", "p2p", "oc_1", "om_1", "你好"));
    mock.expect_sent("oc_1", DENIED_TEXT, Duration::from_secs(3));

    // 60s 内同 chat 再发（不同 event_id）不再重复回复。
    mock.push_event(text_event("ev-2", "p2p", "oc_1", "om_2", "再试一次"));
    mock.assert_no_record(Duration::from_millis(500));

    assert_eq!(handle.stop(), 0, "停止后应优雅退出（退出码 0）");
}

// ---------------------------------------------------------------------------
// 测试 2：快速完成的 p2p 消息直接回复答案
// ---------------------------------------------------------------------------

#[test]
fn allowed_p2p_message_answers() {
    let mock = MockFeishu::start();
    let handle = start_allowed(&mock, TestChat::instant());

    mock.push_event(text_event("ev-1", "p2p", "oc_1", "om_1", "你好"));

    let record = mock.next_record(Duration::from_secs(3));
    assert_eq!(replied(&record), Some(("om_1", ANSWER)));
    mock.assert_no_record(Duration::from_millis(100));

    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 3：群聊未 @ 机器人 → 完全忽略（连提示都不发）
// ---------------------------------------------------------------------------

#[test]
fn group_without_mention_ignored() {
    let mock = MockFeishu::start();
    let handle = start_allowed(&mock, TestChat::instant());

    mock.push_event(text_event("ev-1", "group", "oc_1", "om_1", "随便说说"));
    mock.assert_no_record(Duration::from_millis(500));

    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 4：非文本 / 空文本 / 超长文本各自的提示
// ---------------------------------------------------------------------------

#[test]
fn non_text_empty_and_too_long_hints() {
    let mock = MockFeishu::start();
    let handle = start_allowed(&mock, TestChat::instant());

    // 图片消息默认（SEKAI_FEISHU_IMAGE_INPUT 未启用）：回复未启用提示。
    mock.push_event(data_frame(
        "om-img",
        event_json("ev-img", "p2p", "oc_1", "om-img", "image", "", &[]),
        1,
        0,
    ));
    mock.expect_sent("oc_1", IMAGE_DISABLED_TEXT, Duration::from_secs(3));

    // 其它非文本类型仍回复「V1 仅支持文本消息」。
    mock.push_event(data_frame(
        "om-file",
        event_json("ev-file", "p2p", "oc_1", "om-file", "file", "{}", &[]),
        1,
        0,
    ));
    mock.expect_sent("oc_1", NON_TEXT_TEXT, Duration::from_secs(3));

    // 空白文本 → usage 提示。
    mock.push_event(text_event("ev-empty", "p2p", "oc_1", "om-empty", "   "));
    mock.expect_sent("oc_1", USAGE_TEXT, Duration::from_secs(3));

    // 8193 字节（> 上限 8192）→ 超限提示；同时覆盖 WS 16 位长度与 pbbp 大 payload。
    let long_text = "a".repeat(8_193);
    mock.push_event(text_event("ev-long", "p2p", "oc_1", "om-long", &long_text));
    mock.expect_sent("oc_1", TOO_LONG_TEXT, Duration::from_secs(3));

    drop(handle);
}

// ---------------------------------------------------------------------------
// 入站图片读取（SEKAI_FEISHU_IMAGE_INPUT=on）：下载 → 多模态 → 历史占位
// ---------------------------------------------------------------------------

#[test]
fn image_message_downloads_and_sends_multimodal_to_chat() {
    let mock = MockFeishu::start();
    let chat = TestChat::instant();
    let log = chat.request_log();
    let handle = FeishuHandle::start(chat, image_input_options(&mock));
    mock.wait_connected(1, Duration::from_secs(3));

    mock.push_event(image_event(
        "ev-img-in",
        "p2p",
        "oc_1",
        "om-img-in",
        "img_in_1",
    ));
    match mock.next_record(Duration::from_secs(3)) {
        Recorded::DownloadedImage {
            message_id,
            image_key,
            authorization,
        } => {
            assert_eq!(message_id, "om-img-in");
            assert_eq!(image_key, "img_in_1");
            assert_eq!(authorization, "Bearer t-test");
        }
        other => panic!("首条应为图片下载，实际：{other:?}"),
    }
    let reply = mock.expect_replied_containing("om-img-in", ANSWER, Duration::from_secs(3));
    assert_eq!(reply, ANSWER);
    wait_chat_idle();

    {
        let requests = log.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        let user = request.messages.last().unwrap();
        assert_eq!(user.role, Role::User);
        assert_eq!(user.content.as_deref(), Some("请查看并分析我发送的图片。"));
        assert_eq!(user.images.len(), 1);
        assert_eq!(user.images[0].mime, "image/png");
        assert_eq!(user.images[0].bytes, TINY_PNG);
        let system = request.messages[0].content.as_deref().unwrap();
        assert!(system.contains("用户图片输入"), "{system}");
    }

    // 下一轮纯文本：历史只保留图片占位，不把图片再次发给模型。
    mock.push_event(text_event("ev-next", "p2p", "oc_1", "om-next", "继续"));
    mock.expect_replied("om-next", ANSWER, Duration::from_secs(3));
    wait_chat_idle();
    {
        let requests = log.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let second = &requests[1];
        let users: Vec<_> = second
            .messages
            .iter()
            .filter(|message| message.role == Role::User)
            .collect();
        assert_eq!(users.len(), 2);
        assert_eq!(users[0].content.as_deref(), Some("[用户发送了 1 张图片]"));
        assert!(users[0].images.is_empty());
        assert_eq!(users[1].content.as_deref(), Some("继续"));
        assert!(users[1].images.is_empty());
        let system = second.messages[0].content.as_deref().unwrap();
        assert!(!system.contains("用户图片输入"), "{system}");
    }
    drop(handle);
}

#[test]
fn post_message_with_text_and_image_is_processed() {
    let mock = MockFeishu::start();
    let chat = TestChat::instant();
    let log = chat.request_log();
    let handle = FeishuHandle::start(chat, image_input_options(&mock));
    mock.wait_connected(1, Duration::from_secs(3));

    mock.push_event(post_event(
        "ev-post",
        "oc_1",
        "om-post",
        "描述这张图",
        "img_post_1",
    ));
    match mock.next_record(Duration::from_secs(3)) {
        Recorded::DownloadedImage { image_key, .. } => assert_eq!(image_key, "img_post_1"),
        other => panic!("首条应为图片下载，实际：{other:?}"),
    }
    mock.expect_replied("om-post", ANSWER, Duration::from_secs(3));
    wait_chat_idle();

    let requests = log.lock().unwrap();
    let user = requests[0].messages.last().unwrap();
    assert_eq!(user.content.as_deref(), Some("描述这张图"));
    assert_eq!(user.images.len(), 1);
    drop(requests);
    drop(handle);
}

#[test]
fn quoted_image_parent_is_fetched_and_attached() {
    let mock = MockFeishu::start();
    let chat = TestChat::instant();
    let log = chat.request_log();
    let handle = FeishuHandle::start(chat, image_input_options(&mock));
    mock.wait_connected(1, Duration::from_secs(3));

    mock.push_event(reply_text_event(
        "ev-quote",
        "oc_1",
        "om-quote",
        "om-parent-img",
        "这张图是什么",
    ));
    match mock.next_record(Duration::from_secs(3)) {
        Recorded::FetchedMessage { message_id } => assert_eq!(message_id, "om-parent-img"),
        other => panic!("首条应为引用消息查询，实际：{other:?}"),
    }
    match mock.next_record(Duration::from_secs(3)) {
        Recorded::DownloadedImage {
            message_id,
            image_key,
            ..
        } => {
            assert_eq!(message_id, "om-parent-img");
            assert_eq!(image_key, "img_parent_1");
        }
        other => panic!("第二条应为引用图片下载，实际：{other:?}"),
    }
    mock.expect_replied("om-quote", ANSWER, Duration::from_secs(3));
    wait_chat_idle();

    let requests = log.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let user = requests[0].messages.last().unwrap();
    assert_eq!(user.role, Role::User);
    assert_eq!(user.content.as_deref(), Some("这张图是什么"));
    assert_eq!(user.images.len(), 1);
    assert_eq!(user.images[0].bytes, TINY_PNG);
    let system = requests[0].messages[0].content.as_deref().unwrap();
    assert!(system.contains("用户图片输入"), "{system}");
    drop(requests);
    drop(handle);
}

#[test]
fn image_download_failure_replies_and_skips_llm() {
    let mock = MockFeishu::start();
    mock.fail_image_download();
    let chat = TestChat::instant();
    let log = chat.request_log();
    let handle = FeishuHandle::start(chat, image_input_options(&mock));
    mock.wait_connected(1, Duration::from_secs(3));

    mock.push_event(image_event(
        "ev-img-fail",
        "p2p",
        "oc_1",
        "om-img-fail",
        "img_fail",
    ));
    match mock.next_record(Duration::from_secs(3)) {
        Recorded::DownloadedImage { image_key, .. } => assert_eq!(image_key, "img_fail"),
        other => panic!("首条应为图片下载，实际：{other:?}"),
    }
    let text =
        mock.expect_replied_containing("om-img-fail", "读取图片失败", Duration::from_secs(3));
    assert!(text.contains("99991672"), "{text}");
    mock.assert_no_record(Duration::from_millis(100));
    assert!(log.lock().unwrap().is_empty(), "图片读取失败不应调用 LLM");
    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 5：同一 event_id 重投 → 只处理一次
// ---------------------------------------------------------------------------

#[test]
fn duplicate_event_id_processed_once() {
    let mock = MockFeishu::start();
    let handle = start_allowed(&mock, TestChat::instant());

    let frame = text_event("ev-dup", "p2p", "oc_1", "om-dup", "你好");
    mock.push_event(frame.clone());
    mock.expect_replied("om-dup", ANSWER, Duration::from_secs(3));
    wait_chat_idle();

    // 服务端 3s 未 ack 重投同事件：event_id 去重后静默丢弃。
    mock.push_event(frame);
    mock.assert_no_record(Duration::from_millis(500));

    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 6：pbbp 分片（sum=2、seq=0/1）→ 两帧各 ack 一次，重组后正常回复
// ---------------------------------------------------------------------------

#[test]
fn fragmented_event_reassembled_and_acked() {
    let mock = MockFeishu::start();
    let handle = start_allowed(&mock, TestChat::instant());

    let payload = event_json("ev-frag", "p2p", "oc_1", "om-frag", "text", "分片消息", &[]);
    let split = payload.len() / 2;
    mock.push_event(data_frame("om-frag", payload[..split].to_vec(), 2, 0));
    mock.push_event(data_frame("om-frag", payload[split..].to_vec(), 2, 1));

    // 每个分片先 ack（先 ack 再投递）；凑齐后才进 dispatch。
    mock.wait_ack(2, Duration::from_secs(3));
    mock.expect_replied("om-frag", ANSWER, Duration::from_secs(3));
    assert_eq!(
        mock.ack_frames(),
        2,
        "两条分片帧应各回一个 ack（不应多也不应少）"
    );

    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 7：同 chat 在途时新消息 → 忙拒
// ---------------------------------------------------------------------------

#[test]
fn busy_rejected_while_running() {
    let mock = MockFeishu::start();
    let handle = start_allowed(&mock, TestChat::slow());

    mock.push_event(text_event("ev-1", "p2p", "oc_1", "om-1", "第一条"));
    mock.push_event(text_event("ev-2", "p2p", "oc_1", "om-2", "第二条"));
    mock.expect_replied("om-2", BUSY_CHAT_TEXT, Duration::from_secs(3));

    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 8：/cancel 空闲与在途两种回复
// ---------------------------------------------------------------------------

#[test]
fn cancel_idle_and_in_flight() {
    let mock = MockFeishu::start();
    let mut chat = TestChat::slow();
    chat.delay = Duration::from_millis(3000);
    let handle = start_allowed(&mock, chat);

    // 1）没有运行中任务时的 /cancel。
    mock.push_event(text_event("ev-c1", "p2p", "oc_1", "om-c1", "/cancel"));
    mock.expect_replied("om-c1", CANCEL_IDLE_TEXT, Duration::from_secs(3));

    // 2）慢消息在途时的 /cancel。
    mock.push_event(text_event("ev-1", "p2p", "oc_1", "om-1", "慢任务"));
    mock.expect_replied("om-1", ACK_TEXT, Duration::from_secs(3));
    mock.push_event(text_event("ev-c2", "p2p", "oc_1", "om-c2", "/cancel"));
    mock.expect_replied("om-c2", CANCEL_OK_TEXT, Duration::from_secs(3));
    mock.expect_replied("om-1", "已取消", Duration::from_secs(3));

    drop(handle);
}

#[test]
fn group_topics_run_independently_and_only_the_owner_can_cancel() {
    let mock = MockFeishu::start();
    let mut chat = TestChat::slow();
    chat.delay = Duration::from_secs(3);
    let mut options = feishu_options(&mock);
    options.allow_chats = vec!["oc_group".into()];
    options.ack = false;
    let handle = FeishuHandle::start(chat, options);
    mock.wait_connected(1, Duration::from_secs(3));

    let push = |id: &str, thread: &str, parent: &str, sender: &str, text: &str| {
        let text = format!("@_bot {text}");
        let payload = event_json(id, "group", "oc_group", id, "text", &text, &["@_bot"]);
        let mut payload = Json::parse(std::str::from_utf8(&payload).unwrap()).unwrap();
        let mut event = payload.get("event").unwrap().clone();
        let mut message = event.get("message").unwrap().clone();
        message
            .set("thread_id", Json::string(thread))
            .set("parent_id", Json::string(parent));
        let mut user = event.get("sender").unwrap().clone();
        user.set(
            "sender_id",
            Json::object(vec![("open_id", Json::string(sender))]),
        );
        event.set("message", message).set("sender", user);
        payload.set("event", event);
        mock.push_event(data_frame(
            id,
            payload.to_compact_string().into_bytes(),
            1,
            0,
        ));
    };
    let timeout = Duration::from_secs(4);
    push("om-a", "omt-a", "", "ou_1", "任务 A");
    push("om-b", "omt-b", "", "ou_2", "任务 B");
    push("om-status", "omt-b", "om-b", "ou_2", "/status");
    mock.expect_replied_containing("om-status", "正在处理，已等待", timeout);
    push("om-denied", "omt-a", "om-a", "ou_2", "/cancel");
    mock.expect_replied("om-denied", "只有任务发起人可以取消。", timeout);
    push("om-cancel", "omt-a", "om-a", "ou_1", "/cancel");
    mock.expect_replied("om-cancel", CANCEL_OK_TEXT, timeout);

    let first = mock.next_record(timeout);
    let second = mock.next_record(timeout);
    let mut terminal = [replied(&first).unwrap(), replied(&second).unwrap()];
    terminal.sort_unstable();
    assert_eq!(terminal, [("om-a", "已取消"), ("om-b", ANSWER)]);
    drop(handle);
}

#[test]
fn failed_reply_can_be_recovered_without_executing_again() {
    let mock = MockFeishu::start();
    let chat = TestChat::instant();
    let calls = chat.request_log();
    let handle = start_allowed(&mock, chat);
    let timeout = Duration::from_secs(3);

    mock.push_event(text_event(
        "ev-1",
        "p2p",
        "oc_1",
        "om-undelivered",
        "查状态",
    ));
    mock.expect_replied("om-undelivered", ANSWER, timeout);
    wait_chat_idle();
    mock.push_event(text_event("ev-2", "p2p", "oc_1", "om-status", "/status"));
    mock.expect_replied_containing("om-status", "回复发送失败", timeout);
    mock.push_event(text_event("ev-3", "p2p", "oc_1", "om-result", "/result"));
    mock.expect_replied("om-result", ANSWER, timeout);
    assert_eq!(calls.lock().unwrap().len(), 1);
    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 9：/status 一行状态
// ---------------------------------------------------------------------------

#[test]
fn status_line() {
    let mock = MockFeishu::start();
    let handle = start_allowed(&mock, TestChat::instant());

    mock.push_event(text_event("ev-st", "p2p", "oc_1", "om-st", "/status"));
    let record = mock.next_record(Duration::from_secs(3));
    let (message_id, text) = replied(&record).expect("status 应回复原消息");
    assert_eq!(message_id, "om-st");
    assert!(text.contains("链路：tcp"), "status 文本：{text}");
    assert!(
        text.contains("在线 Worker：1 个（w-1）"),
        "status 文本：{text}"
    );
    assert!(text.contains("飞书任务："), "status 文本：{text}");
    assert!(text.contains("本会话：空闲"), "status 文本：{text}");

    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 10：60 msg/min 限流 → 第 61 条被限流
// ---------------------------------------------------------------------------

#[test]
fn rate_limited_after_sixty() {
    let mock = MockFeishu::start();
    let handle = start_allowed(&mock, TestChat::instant());

    // 串行发 60 条（每条等到回复再发下一条；每条 event_id/message_id 各异）。
    for index in 0..60 {
        let event_id = format!("ev-rl-{index}");
        let message_id = format!("om-rl-{index}");
        mock.push_event(text_event(&event_id, "p2p", "oc_1", &message_id, "计数"));
        mock.expect_replied(&message_id, ANSWER, Duration::from_secs(3));
        wait_chat_idle();
    }

    // 第 61 条：滑动窗口满 60 → 限流提示（不再进 Agent）。
    mock.push_event(text_event("ev-rl-60", "p2p", "oc_1", "om-rl-60", "计数"));
    mock.expect_sent("oc_1", RATE_TEXT, Duration::from_secs(3));

    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 11：断线重连后仍能收事件并回复
// ---------------------------------------------------------------------------

#[test]
fn reconnect_delivers_after_disconnect() {
    let mock = MockFeishu::start();
    let handle = start_allowed(&mock, TestChat::instant());

    mock.push_event(text_event("ev-1", "p2p", "oc_1", "om-1", "重连前"));
    mock.expect_replied("om-1", ANSWER, Duration::from_secs(3));
    wait_chat_idle();

    // 断线：客户端应重新调 endpoint（次数 +1）并完成第二次 WS 握手。
    mock.disconnect();
    mock.wait_connected(2, Duration::from_secs(5));
    assert!(
        mock.endpoint_calls() >= 2,
        "重连应重新获取连接端点（实际 {} 次）",
        mock.endpoint_calls()
    );

    mock.push_event(text_event("ev-2", "p2p", "oc_1", "om-2", "重连后"));
    mock.expect_replied("om-2", ANSWER, Duration::from_secs(3));

    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 12：ack=false 时只回答案、不发「正在处理」提示
// ---------------------------------------------------------------------------

#[test]
fn ack_can_be_disabled() {
    let mock = MockFeishu::start();
    let mut options = feishu_options(&mock);
    options.allow_users = vec![String::from("ou_1")];
    options.ack = false;
    let handle = FeishuHandle::start(TestChat::instant(), options);
    mock.wait_connected(1, Duration::from_secs(3));

    mock.push_event(text_event("ev-1", "p2p", "oc_1", "om-1", "你好"));
    match mock.next_record(Duration::from_secs(3)) {
        Recorded::Replied { message_id, text } => {
            assert_eq!(message_id, "om-1");
            assert_eq!(text, ANSWER);
        }
        other => panic!("ack=false 时首条应为答案回复，实际：{other:?}"),
    }
    mock.assert_no_record(Duration::from_millis(300));

    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 13：同会话多轮上下文（元数据 + 上一轮问答）
// ---------------------------------------------------------------------------

#[test]
fn same_chat_second_turn_sees_previous_turns_and_metadata() {
    let mock = MockFeishu::start();
    let chat = TestChat::instant();
    let log = chat.request_log();
    let handle = start_allowed(&mock, chat);

    mock.push_event(text_event("ev-1", "p2p", "oc_1", "om-1", "第一问"));
    mock.expect_replied("om-1", ANSWER, Duration::from_secs(3));
    wait_chat_idle();

    mock.push_event(text_event("ev-2", "p2p", "oc_1", "om-2", "第二问"));
    mock.expect_replied("om-2", ANSWER, Duration::from_secs(3));
    wait_chat_idle();

    let requests = log.lock().unwrap();
    assert_eq!(requests.len(), 2, "两轮各一次 LLM 请求");
    let first = &requests[0];
    assert_eq!(first.messages.len(), 2, "首轮无历史");
    let system = first.messages[0].content.as_deref().unwrap();
    for needle in [
        "当前会话（Router 注入）",
        "渠道：feishu",
        "会话 id：oc_1",
        "当前消息 id：om-1",
        "发送者 id：ou_1",
        "消息时间：1700000000000",
    ] {
        assert!(
            system.contains(needle),
            "首轮 system 缺少 {needle}：{system}"
        );
    }
    assert_eq!(first.messages[1].role, Role::User);

    let second = &requests[1];
    assert_eq!(
        second.messages.len(),
        4,
        "第二轮 = system + 上一轮 Q/A + 当前问题"
    );
    assert_eq!(second.messages[1].role, Role::User);
    assert_eq!(second.messages[1].content.as_deref(), Some("第一问"));
    assert_eq!(second.messages[2].role, Role::Assistant);
    assert_eq!(second.messages[2].content.as_deref(), Some(ANSWER));
    assert_eq!(second.messages[3].role, Role::User);
    assert_eq!(second.messages[3].content.as_deref(), Some("第二问"));
    let system = second.messages[0].content.as_deref().unwrap();
    assert!(system.contains("最近对话：1 轮"), "{system}");
    assert!(system.contains("当前消息 id：om-2"), "{system}");

    drop(requests);
    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 14：不同会话之间不串上下文
// ---------------------------------------------------------------------------

#[test]
fn context_is_isolated_between_chats() {
    let mock = MockFeishu::start();
    let chat = TestChat::instant();
    let log = chat.request_log();
    let handle = start_allowed(&mock, chat);

    mock.push_event(text_event("ev-1", "p2p", "oc_1", "om-1", "甲会话的问题"));
    mock.expect_replied("om-1", ANSWER, Duration::from_secs(3));
    wait_chat_idle();

    mock.push_event(text_event("ev-2", "p2p", "oc_2", "om-2", "乙会话的问题"));
    mock.expect_replied("om-2", ANSWER, Duration::from_secs(3));
    wait_chat_idle();

    let requests = log.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    assert_eq!(second.messages.len(), 2, "不同 chat 不应携带对方历史");
    let system = second.messages[0].content.as_deref().unwrap();
    assert!(system.contains("会话 id：oc_2"), "{system}");
    assert!(!system.contains("oc_1"), "不应出现另一会话 id：{system}");
    assert!(
        second
            .messages
            .iter()
            .all(|message| message.content.as_deref() != Some("甲会话的问题")),
        "不应携带另一会话的历史"
    );

    drop(requests);
    drop(handle);
}

// ---------------------------------------------------------------------------
// 测试 15：context_turns=0 → 只有会话元数据，无多轮记忆
// ---------------------------------------------------------------------------

#[test]
fn context_turns_zero_keeps_metadata_only() {
    let mock = MockFeishu::start();
    let chat = TestChat::instant();
    let log = chat.request_log();
    let mut options = feishu_options(&mock);
    options.allow_users = vec![String::from("ou_1")];
    options.context_turns = 0;
    let handle = FeishuHandle::start(chat, options);
    mock.wait_connected(1, Duration::from_secs(3));

    mock.push_event(text_event("ev-1", "p2p", "oc_1", "om-1", "第一问"));
    mock.expect_replied("om-1", ANSWER, Duration::from_secs(3));
    wait_chat_idle();

    mock.push_event(text_event("ev-2", "p2p", "oc_1", "om-2", "第二问"));
    mock.expect_replied("om-2", ANSWER, Duration::from_secs(3));
    wait_chat_idle();

    let requests = log.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    assert_eq!(second.messages.len(), 2, "关闭多轮记忆后不注入历史消息");
    let system = second.messages[0].content.as_deref().unwrap();
    assert!(system.contains("会话 id：oc_1"), "{system}");
    assert!(system.contains("当前消息 id：om-2"), "{system}");
    assert!(
        !system.contains("最近对话"),
        "0 轮不应渲染历史计数：{system}"
    );

    drop(requests);
    drop(handle);
}

// ---------------------------------------------------------------------------
// 图片生成（SEKAI_IMAGE_*）：generate_image → 生成 API → 上传 → 图片回复 → 文本回复
// ---------------------------------------------------------------------------

/// 已配置图像生成时的飞书运行参数（图像 API 指向同一假 HTTP 服务端）。
fn image_options(mock: &MockFeishu) -> FeishuOptions {
    let mut options = feishu_options(mock);
    options.allow_users = vec![String::from("ou_1")];
    options.image = Some(ImageConfig {
        base_url: mock.domain.clone(),
        api_key: String::from("image-key"),
        model: String::from("test-image"),
        size: None,
    });
    options
}

/// 第一轮调用 generate_image，收到成功工具结果后返回最终文本。
#[derive(Clone)]
struct ImageChat;

impl ChatClient for ImageChat {
    fn chat(&mut self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        assert!(
            request
                .tools
                .iter()
                .any(|tool| tool.name == "generate_image"),
            "已配置图像生成时应注入 generate_image 工具"
        );
        let system = request.messages[0].content.as_deref().unwrap_or_default();
        assert!(
            system.contains("图片生成（飞书画图）"),
            "system 应包含画图提示：{system}"
        );
        let tool_result = request
            .messages
            .iter()
            .find(|message| message.role == Role::Tool);
        let calls = if let Some(message) = tool_result {
            let json = Json::parse(message.content.as_ref().unwrap()).unwrap();
            assert_eq!(json.get("ok").and_then(Json::as_bool), Some(true));
            assert_eq!(
                json.get_path(&["data", "status"]).and_then(Json::as_str),
                Some("queued_for_delivery")
            );
            Vec::new()
        } else {
            vec![ToolCall {
                id: String::from("image-call"),
                name: String::from("generate_image"),
                arguments: String::from(r#"{"prompt":"一只橘猫","size":"1024x1024"}"#),
            }]
        };
        Ok(ChatResponse {
            model: String::from("test"),
            content: Some(String::from("画好了")),
            reasoning_content: None,
            tool_calls: calls,
            finish_reason: None,
            usage: Usage::default(),
        })
    }
}

/// 收到 image_api_error 后如实返回失败文本。
#[derive(Clone)]
struct ImageFailureChat;

impl ChatClient for ImageFailureChat {
    fn chat(&mut self, request: &ChatRequest) -> Result<ChatResponse, LlmError> {
        let tool_result = request
            .messages
            .iter()
            .find(|message| message.role == Role::Tool);
        let calls = if let Some(message) = tool_result {
            let json = Json::parse(message.content.as_ref().unwrap()).unwrap();
            assert_eq!(json.get("ok").and_then(Json::as_bool), Some(false));
            assert_eq!(
                json.get_path(&["error", "code"]).and_then(Json::as_str),
                Some("image_api_error"),
                "失败结果：{json:?}"
            );
            Vec::new()
        } else {
            vec![ToolCall {
                id: String::from("image-fail-call"),
                name: String::from("generate_image"),
                arguments: String::from(r#"{"prompt":"一只橘猫"}"#),
            }]
        };
        Ok(ChatResponse {
            model: String::from("test"),
            content: Some(String::from("画图失败了")),
            reasoning_content: None,
            tool_calls: calls,
            finish_reason: None,
            usage: Usage::default(),
        })
    }
}

#[test]
fn image_generation_uploads_and_replies_image_then_text() {
    let mock = MockFeishu::start();
    let handle = FeishuHandle::start(ImageChat, image_options(&mock));
    mock.wait_connected(1, Duration::from_secs(3));

    mock.push_event(text_event(
        "ev-image",
        "p2p",
        "oc_1",
        "om-image",
        "画一只橘猫",
    ));

    match mock.next_record(Duration::from_secs(3)) {
        Recorded::ImageGenerated {
            model,
            prompt,
            authorization,
        } => {
            assert_eq!(model, "test-image");
            assert_eq!(prompt, "一只橘猫");
            assert_eq!(authorization, "Bearer image-key");
        }
        other => panic!("首条应为图像生成请求，实际：{other:?}"),
    }
    match mock.next_record(Duration::from_secs(3)) {
        Recorded::UploadedImage {
            content_type,
            authorization,
            body,
        } => {
            assert_eq!(authorization, "Bearer t-test");
            assert!(
                content_type.starts_with("multipart/form-data; boundary="),
                "上传 Content-Type：{content_type}"
            );
            let text = String::from_utf8_lossy(&body);
            assert!(text.contains("name=\"image_type\""), "{text}");
            assert!(text.contains("\r\n\r\nmessage\r\n"), "{text}");
            assert!(text.contains("filename=\"image.png\""), "{text}");
            assert!(text.contains("Content-Type: image/png"), "{text}");
            assert!(
                body.windows(TINY_PNG.len())
                    .any(|window| window == TINY_PNG),
                "上传请求体应包含生成的图片字节"
            );
        }
        other => panic!("第二条应为图片上传，实际：{other:?}"),
    }
    match mock.next_record(Duration::from_secs(3)) {
        Recorded::RepliedImage {
            message_id,
            image_key,
        } => {
            assert_eq!(message_id, "om-image");
            assert_eq!(image_key, IMAGE_KEY);
        }
        other => panic!("第三条应为图片回复，实际：{other:?}"),
    }
    assert_eq!(
        replied(&mock.next_record(Duration::from_secs(3))),
        Some(("om-image", "画好了")),
        "图片之后应发送文本回复"
    );
    mock.assert_no_record(Duration::from_millis(100));
    drop(handle);
}

#[test]
fn image_generation_failure_reports_tool_error_and_skips_upload() {
    let mock = MockFeishu::start();
    mock.fail_image_generation();
    let handle = FeishuHandle::start(ImageFailureChat, image_options(&mock));
    mock.wait_connected(1, Duration::from_secs(3));

    mock.push_event(text_event(
        "ev-image-fail",
        "p2p",
        "oc_1",
        "om-fail",
        "画一只橘猫",
    ));

    match mock.next_record(Duration::from_secs(3)) {
        Recorded::ImageGenerated { prompt, .. } => assert_eq!(prompt, "一只橘猫"),
        other => panic!("首条应为图像生成请求，实际：{other:?}"),
    }
    assert_eq!(
        replied(&mock.next_record(Duration::from_secs(3))),
        Some(("om-fail", "画图失败了")),
        "生成失败时不应上传或发送图片，只回文本"
    );
    mock.assert_no_record(Duration::from_millis(100));
    drop(handle);
}

#[test]
fn image_upload_failure_still_delivers_text_reply() {
    let mock = MockFeishu::start();
    mock.fail_image_upload();
    let handle = FeishuHandle::start(ImageChat, image_options(&mock));
    mock.wait_connected(1, Duration::from_secs(3));

    mock.push_event(text_event(
        "ev-upload-fail",
        "p2p",
        "oc_1",
        "om-upload-fail",
        "画一只橘猫",
    ));

    match mock.next_record(Duration::from_secs(3)) {
        Recorded::ImageGenerated { .. } => {}
        other => panic!("首条应为图像生成请求，实际：{other:?}"),
    }
    match mock.next_record(Duration::from_secs(3)) {
        Recorded::UploadedImage { .. } => {}
        other => panic!("第二条应为图片上传，实际：{other:?}"),
    }
    assert_eq!(
        replied(&mock.next_record(Duration::from_secs(3))),
        Some(("om-upload-fail", "画好了")),
        "上传失败不应阻断文本回复"
    );
    mock.assert_no_record(Duration::from_millis(100));
    drop(handle);
}
// ---------------------------------------------------------------------------
// 真连冒烟（`#[ignore]`，CI 不跑；见 docs/sekai-feishu.md §10）
// ---------------------------------------------------------------------------

/// 用真实凭据验证「endpoint → WS 握手 → 长连接建立 → 干净退出」。
///
/// 运行方式（需真实企业自建应用且已发布）：
///
/// ```text
/// $env:SEKAI_REAL_FEISHU=1
/// $env:SEKAI_FEISHU_APP_ID="cli_..."
/// $env:SEKAI_FEISHU_APP_SECRET="..."
/// cargo test -p sekai-router --test feishu_mock -- --ignored real_feishu_connect_smoke
/// ```
///
/// 只验证链路（不发消息、不调 LLM）：3s 内 `run` 不返回 3/4 即视为连上；
/// 置停止标志后应返回 0。
#[test]
#[ignore = "真连冒烟：需 SEKAI_REAL_FEISHU=1 与真实 SEKAI_FEISHU_APP_ID/_APP_SECRET"]
fn real_feishu_connect_smoke() {
    if std::env::var("SEKAI_REAL_FEISHU").as_deref() != Ok("1") {
        eprintln!("跳过：未设置 SEKAI_REAL_FEISHU=1");
        return;
    }
    let app_id = std::env::var("SEKAI_FEISHU_APP_ID").expect("缺少 SEKAI_FEISHU_APP_ID");
    let app_secret =
        std::env::var("SEKAI_FEISHU_APP_SECRET").expect("缺少 SEKAI_FEISHU_APP_SECRET");
    let domain = std::env::var("SEKAI_FEISHU_DOMAIN")
        .unwrap_or_else(|_| String::from("https://open.feishu.cn"));
    let options = FeishuOptions {
        app_id,
        app_secret,
        domain,
        allow_users: Vec::new(),
        allow_chats: Vec::new(),
        task_admin: None,
        reminder_file: None,
        ack: true,
        max_steps: None,
        context_turns: 8,
        image_input: false,
        link: LinkMode::Tcp,
        http_timeout: Duration::from_secs(10),
        image: None,
    };
    let handle = FeishuHandle::start(TestChat::instant(), options);
    // 真连握手与 endpoint 往返需要时间；提前返回（3/4）说明链路没建立。
    thread::sleep(Duration::from_secs(3));
    let code = handle.stop();
    assert_eq!(code, 0, "真连长连接未建立（退出码 {code}）");
}
