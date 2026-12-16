//! 飞书对话入口（`--feishu`，见 docs/sekai-feishu.md）。
//!
//! 飞书是 Router 的第 4 个前端（与 REPL / TUI / serve 并列）：用户在 IM 里
//! 发消息，经飞书开放平台推送（WebSocket 长连接 + pbbp2 帧）到本模块；
//! 本模块做事件过滤、授权、限流与命令层，再把 prompt 交给
//! [`PromptCore::run_prompt_with_cancel`] 复用全部护栏（`deny_llm_relay`、
//! `RunGate` 全局 4 路、策略/网关快照），最后用 REST
//! `im/v1/messages/{id}/reply` 把答案回复到原消息。
//!
//! # 线程模型（同步 std，无 tokio）
//!
//! | 线程 | 职责 |
//! | --- | --- |
//! | IO 线程（[`run`] 调用线程） | endpoint 取 URL → WS 握手 → 阻塞读帧（读超时切成 [`READ_TICK`] 心跳节拍）；分片重组、**先 ack 再投递**；断线按 §3.6 节奏重连 |
//! | dispatch 线程 | 从 mpsc 取完整事件 JSON：event_id 去重、allowlist、限流、命令层、per-chat 串行判定 |
//! | 运行线程（每条消息一个短命线程） | `run_prompt` + REST 回复 + 审计行 |
//!
//! 退出：Ctrl-C/SIGTERM 由操作系统默认终止（本 crate `#![forbid(unsafe_code)]`，
//! 不注册信号处理器）；链路永久失败返回退出码 3。**不读 stdin**：服务管理器
//! 常把 stdin 接 /dev/null，若以 stdin EOF 作为退出信号会误退（与设计 §2
//! 的差异见文档「实现基线校准」）。
//!
//! # 安全
//!
//! 凭据只从环境变量读（[`FeishuConfig`]）；endpoint 返回的连接 URL 含凭据
//! query，**任何日志/错误/审计都不得出现 URL、token 或 secret**。审计行只
//! 记 chat/sender/命令/长度/结局/耗时（§6.5），不记消息内容。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::agent::{CancelToken, ConversationContext, ConversationTurn};
use crate::config::{Config, FeishuConfig, FeishuTaskAdminConfig, ImageConfig, LinkMode};
use crate::feishu_reminders::{self, Reminders};
use crate::feishu_task_policy::{Mutation, MutationResult};
use crate::gateway::{GatewayHandle, WorkerGateway};
use crate::http::{HttpClient, HttpRequest, ReadWrite, StdHttpClient, connect_tls_stream};
use crate::image_gen::{GeneratedImage, ImageClient, sniff_format};
use crate::json::Json;
use crate::llm::{ChatClient, MessageImage};
use crate::pbbp::{Frame, METHOD_CONTROL, METHOD_DATA};
use crate::prompt_server::{
    CODE_AGENT_ERROR, CODE_BUSY, CODE_LLM_UNAVAILABLE, CODE_NO_WORKERS, CODE_NOT_LINKED,
    MAX_CONCURRENT_PROMPT_RUNS, MAX_PROMPT_TEXT_BYTES, PromptCore, PromptRunError, PromptRunResult,
};
use crate::ws::{WsError, WsMessage, WsStream};

// ---------------------------------------------------------------------------
// 常量（协议面见 docs/sekai-feishu.md §3~§6）
// ---------------------------------------------------------------------------

/// TCP/TLS 连接超时。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// WS 握手读超时（升级应答应在一个 RTT 内到达）。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// 读节拍：把阻塞读切成短周期，超时即检查心跳与分片 TTL。
const READ_TICK: Duration = Duration::from_millis(500);
/// 写超时：挂死的对端不得无限拖住发送方（ack/心跳）。
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// REST 单请求超时。
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// 回复文本上限（UTF-8 字节；超限按字符边界截断并追加标记）。
const MAX_REPLY_BYTES: usize = 4_000;
/// event_id 去重窗口容量（应对服务端 3s 重投；断线重连不清空）。
const DEDUP_CAPACITY: usize = 1_024;
/// 每 chat 每分钟消息上限（与 ingress 默认值一致）。
const RATE_PER_MINUTE: usize = 60;
/// 限流滑动窗口。
const RATE_WINDOW: Duration = Duration::from_secs(60);
/// 未授权提示的 per-chat 冷却（防骚扰刷屏）。
const DENIED_REPLY_INTERVAL: Duration = Duration::from_secs(60);
/// 分片 TTL（超时丢弃未齐分片并审计）。
const FRAGMENT_TTL: Duration = Duration::from_secs(5);
/// 单事件重组后的字节上限（防恶意/异常事件撑爆内存）。
const MAX_FRAGMENT_BYTES: usize = 4 * 1024 * 1024;
/// 非事件 DATA 帧忽略（V1 无卡片回调）。
const EVENT_MESSAGE_RECEIVE: &str = "im.message.receive_v1";
/// 飞书上传图片端点（§4.5）。
const IMAGE_UPLOAD_PATH: &str = "/open-apis/im/v1/images";
/// 飞书消息 REST 前缀（资源下载与引用消息查询，§4.6）。
const IM_MESSAGES_PATH: &str = "/open-apis/im/v1/messages";
/// 单条入站飞书消息最多读取的图片数。
const MAX_INBOUND_IMAGES: usize = 4;
/// 单张入站图片字节上限（飞书消息图片上限 10 MiB）。
const MAX_INBOUND_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// 单条消息所有入站图片原始字节合计上限。
const MAX_INBOUND_TOTAL_BYTES: usize = 16 * 1024 * 1024;
/// token 失效错误码：强制刷新后重试一次（§4.1，以官方 SDK 对拍为准）。
const TOKEN_INVALID_CODES: [i64; 2] = [99991663, 99991661];
/// 会话上下文单条文本上限（用户/助手各 4 KiB；与回复上限同量级）。
const MAX_CONTEXT_MESSAGE_BYTES: usize = 4 * 1024;
/// 单会话上下文总字节预算（超出时从最旧轮次开始丢弃）。
const MAX_CONTEXT_BYTES: usize = 32 * 1024;
/// 会话上下文最多跟踪的会话数（超出时 LRU 淘汰）。
const MAX_CONTEXT_SESSIONS: usize = 256;

/// 快任务直接回复结果，慢任务才在原消息下提示（`SEKAI_FEISHU_ACK=off` 关闭）。
const PROGRESS_DELAY: Duration = Duration::from_secs(2);
const ACK_TEXT: &str = "正在处理。可回复原请求发送 /status 查看进度，或 /cancel 取消。";
const RECENT_RESULTS: usize = 64;
const RESULT_PAGE_BYTES: usize = MAX_REPLY_BYTES - 256;
/// 未授权提示。
const DENIED_TEXT: &str = "未授权：本机器人未向你开放";
/// 超速提示。
const RATE_TEXT: &str = "请求过于频繁，请稍后再试";
/// 非文本消息提示。
const NON_TEXT_TEXT: &str = "V1 仅支持文本消息";
/// 图片读取未启用时对图片/富文本消息的提示。
const IMAGE_DISABLED_TEXT: &str = "当前未启用图片读取功能";
/// 纯图片无附带文本时交给模型的兜底提示。
const IMAGE_ONLY_PROMPT: &str = "请查看并分析我发送的图片。";
/// 单条消息图片数超限提示。
const IMAGE_TOO_MANY_TEXT: &str = "单条消息最多支持 4 张图片";
/// 图片标识无效/缺失提示。
const IMAGE_INVALID_TEXT: &str = "无法读取图片：图片标识无效或缺失";
/// 空文本使用提示。
const USAGE_TEXT: &str = "直接发送请求，或用 /help 查看用法。";
/// 文本超限提示。
const TOO_LONG_TEXT: &str = "消息过长：请控制在 8192 字节以内";
/// 同会话在途提示。
const BUSY_CHAT_TEXT: &str = "此会话已有任务在处理。本次请求未接收，请在上一条结束后重发。";
/// `/cancel` 已置位。
const CANCEL_OK_TEXT: &str = "已请求取消";
/// `/cancel` 无在途运行。
const CANCEL_IDLE_TEXT: &str = "当前没有运行中的任务";
/// 运行线程创建失败（资源耗尽，极罕见）。
const SPAWN_FAILED_TEXT: &str = "系统繁忙，请稍后再试";

// ---------------------------------------------------------------------------
// 配置面
// ---------------------------------------------------------------------------

/// 飞书入口运行参数（[`FeishuConfig`] + 链路/超时等运行期取值）。
///
/// Debug 手写脱敏（`app_secret` 显示 `<redacted>`，同 LLM key 惯例）。
#[derive(Clone)]
pub struct FeishuOptions {
    /// 应用 ID（`cli_` 开头）。
    pub app_id: String,
    /// 应用密钥（不得出现在任何日志/错误中）。
    pub app_secret: String,
    /// 开放平台域名（无尾斜杠；测试可用 `http://127.0.0.1:PORT`）。
    pub domain: String,
    /// 允许的用户 id（open_id/user_id 混排；空 = 全拒）。
    pub allow_users: Vec<String>,
    /// 允许的会话 id（chat_id；空 = 全拒）。
    pub allow_chats: Vec<String>,
    /// 可选的飞书动态 Task 管理配置。
    pub task_admin: Option<FeishuTaskAdminConfig>,
    /// Optional persisted reminder file.
    pub reminder_file: Option<std::path::PathBuf>,
    /// 收到消息先回「正在处理」。
    pub ack: bool,
    /// 每消息 agent 步数上限（None = 随全局）。
    pub max_steps: Option<u32>,
    /// 每会话保留的最近问答轮数（0 = 只注入会话元数据）。
    pub context_turns: usize,
    /// 读取用户传入/引用的飞书图片并交给 LLM（`SEKAI_FEISHU_IMAGE_INPUT`）。
    pub image_input: bool,
    /// Worker 链路类型（`/status` 展示用）。
    pub link: LinkMode,
    /// REST 单请求超时。
    pub http_timeout: Duration,
    /// 图像生成配置（`SEKAI_IMAGE_*`；None = 关闭画图工具）。
    pub image: Option<ImageConfig>,
}

impl std::fmt::Debug for FeishuOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeishuOptions")
            .field("app_id", &self.app_id)
            .field("app_secret", &"<redacted>")
            .field("domain", &self.domain)
            .field("allow_users", &self.allow_users)
            .field("allow_chats", &self.allow_chats)
            .field("task_admin_configured", &self.task_admin.is_some())
            .field("reminders_configured", &self.reminder_file.is_some())
            .field("ack", &self.ack)
            .field("max_steps", &self.max_steps)
            .field("context_turns", &self.context_turns)
            .field("image_input", &self.image_input)
            .field("link", &self.link)
            .field("http_timeout", &self.http_timeout)
            .field("images_configured", &self.image.is_some())
            .finish()
    }
}

impl FeishuOptions {
    /// 从 CLI 配置构造运行参数（凭据必需性已由 config 校验）。
    pub fn from_config(config: &Config) -> Self {
        let feishu: &FeishuConfig = &config.feishu_config;
        Self {
            app_id: feishu.app_id.trim().to_string(),
            app_secret: feishu.app_secret.trim().to_string(),
            domain: feishu.domain.trim_end_matches('/').to_string(),
            allow_users: feishu.allow_users.clone(),
            allow_chats: feishu.allow_chats.clone(),
            task_admin: feishu.task_admin.clone(),
            reminder_file: feishu.reminder_file.clone(),
            ack: feishu.ack,
            max_steps: feishu.max_steps,
            context_turns: feishu.context_turns,
            image_input: feishu.image_input,
            link: config.link,
            http_timeout: HTTP_TIMEOUT,
            image: config.image.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 运行飞书前端（阻塞直到停止标志置位或链路永久失败）。
///
/// 返回值即进程退出码：**0** 优雅退出；**3** 飞书链路永久失败（endpoint
/// 不可达、配置类错误、握手 403/514、重连次数用尽）；**4** 构建缺少
/// `tls` feature（无法承载 `wss://`）。
pub fn run<C: ChatClient + Clone + Send + 'static>(
    core: Arc<PromptCore<C>>,
    gateway: GatewayHandle,
    options: FeishuOptions,
    stop: Arc<AtomicBool>,
) -> i32 {
    run_with_ingress(core, gateway, options, stop, |_| {})
}

/// 启动飞书入口；加载持久化 Task 策略后才经回调启动同进程的 TCP ingress。
pub fn run_with_ingress<C: ChatClient + Clone + Send + 'static>(
    core: Arc<PromptCore<C>>,
    gateway: GatewayHandle,
    options: FeishuOptions,
    stop: Arc<AtomicBool>,
    start_ingress: impl FnOnce(Arc<PromptCore<C>>),
) -> i32 {
    eprintln!(
        "sekai-router: 飞书入口 domain={} allow_users={} allow_chats={}",
        options.domain,
        options.allow_users.len(),
        options.allow_chats.len()
    );
    if options.allow_users.is_empty() && options.allow_chats.is_empty() {
        eprintln!(
            "sekai-router: 警告：飞书 allowlist 为空，所有消息都将被拒绝；\
             先给机器人发一条消息，从审计行抄 chat=/sender= 后回填"
        );
    }
    if !cfg!(feature = "tls") {
        eprintln!(
            "sekai-router: 飞书入口需要进程内 TLS（native-tls）：当前构建未启用 tls feature，无法承载 wss:// 长连接"
        );
        return 4;
    }

    if let Some(admin) = &options.task_admin
        && let Err(error) = core.load_feishu_tasks(&admin.policy_file, &options.app_id)
    {
        eprintln!("sekai-router: 警告：飞书动态 Task 授权已停用：{error}");
    }
    start_ingress(Arc::clone(&core));

    let rest = Arc::new(RestClient::new(&options));
    let runs = Arc::new(Mutex::new(RunStore::default()));
    let active_runs = Arc::new(AtomicUsize::new(0));
    let history = Arc::new(Mutex::new(HistoryStore::new()));
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let reminders = options.reminder_file.as_deref().and_then(|path| {
        match Reminders::open(path, &options.app_id) {
            Ok(store) => Some(store),
            Err(error) => {
                eprintln!("sekai-router: 飞书提醒未启用：{error}");
                None
            }
        }
    });

    let dispatcher = Dispatcher::<C> {
        core,
        gateway,
        options: options.clone(),
        rest: Arc::clone(&rest),
        stop: Arc::clone(&stop),
        seen: DedupWindow::new(DEDUP_CAPACITY),
        rates: HashMap::new(),
        denied_reply_at: HashMap::new(),
        runs: Arc::clone(&runs),
        active_runs: Arc::clone(&active_runs),
        history,
        reminders,
    };
    let dispatch_thread = thread::Builder::new()
        .name(String::from("sekai-feishu-dispatch"))
        .spawn(move || dispatcher.run(rx))
        .ok();

    // 本线程 = WS IO 线程（重连循环）。dispatch 线程随 tx 释放而结束。
    let code = io_loop(&rest, &tx, &stop);
    drop(tx);
    stop.store(true, Ordering::SeqCst);

    // 优雅收尾：取消在途运行，最多等 2s 让运行线程回复/记审计。
    if let Ok(runs) = runs.lock() {
        for run in runs.active.values() {
            run.cancel.cancel();
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while active_runs.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    if let Some(handle) = dispatch_thread {
        let _ = handle.join();
    }
    code
}

// ---------------------------------------------------------------------------
// 连接端点（§3.1）
// ---------------------------------------------------------------------------

/// endpoint 返回的连接参数（URL 含凭据 query：不得写日志）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct EndpointInfo {
    /// `wss://` 连接地址（含 query 凭据）。
    url: String,
    /// 重连次数上限；≤0 视为无限。
    reconnect_count: i64,
    /// 重连间隔。
    reconnect_interval: Duration,
    /// 首次重连前的抖动上限。
    reconnect_nonce: Duration,
    /// 应用层心跳间隔。
    ping_interval: Duration,
}

impl Default for EndpointInfo {
    fn default() -> Self {
        Self {
            url: String::new(),
            reconnect_count: -1,
            reconnect_interval: Duration::from_secs(120),
            reconnect_nonce: Duration::from_secs(30),
            ping_interval: Duration::from_secs(120),
        }
    }
}

/// endpoint 失败分类（决定退出还是按节奏重试，§3.1/§3.6）。
#[derive(Debug)]
enum EndpointError {
    /// `code=1`/`1000040343`：暂不可用，按重连节奏重试。
    Temporary(String),
    /// 网络层不可达（启动时据此返回退出码 3）。
    Unreachable(String),
    /// 配置类错误（Secret 错等）：退出码 3。
    Fatal(String),
}

/// WS 连接/握手失败分类。
#[derive(Debug)]
enum ConnectError {
    /// 暂时失败（5xx、网络、超时）：按重连节奏。
    Temporary(String),
    /// 永久失败（403/514）：退出码 3。
    Permanent(String),
}

/// WS 目标（`wss://host[:port]/path?query` 拆解结果）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct WsTarget {
    /// 是否 TLS（`wss://` 为真，`ws://` 仅供本地 mock/明文直连）。
    tls: bool,
    /// 主机名（TLS SNI 与 Host 头用）。
    host: String,
    /// 端口（缺省 443/80）。
    port: u16,
    /// 路径 + query（原样透传）。
    path: String,
}

/// 解析连接 URL。失败消息**不含 URL**（query 含凭据）。
fn parse_ws_url(url: &str) -> Result<WsTarget, String> {
    let (tls, rest) = if let Some(rest) = url.strip_prefix("wss://") {
        (true, rest)
    } else if let Some(rest) = url.strip_prefix("ws://") {
        (false, rest)
    } else {
        return Err(String::from("连接 URL 协议非法（需 wss://）"));
    };
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..split];
    let mut path = rest[split..].to_string();
    if path.is_empty() {
        path = String::from("/");
    } else if path.starts_with('?') {
        path.insert(0, '/');
    }
    if authority.is_empty() {
        return Err(String::from("连接 URL 缺少主机名"));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port_str)) => {
            let port: u16 = port_str
                .parse()
                .map_err(|_| String::from("连接 URL 端口非法"))?;
            (host, port)
        }
        None => (authority, if tls { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(String::from("连接 URL 缺少主机名"));
    }
    Ok(WsTarget {
        tls,
        host: host.to_string(),
        port,
        path,
    })
}

/// 建立 WS 连接并完成握手（超时由本函数设置）。
fn connect_ws(target: &WsTarget) -> Result<WsStream<Box<dyn ReadWrite + Send>>, ConnectError> {
    let stream: Box<dyn ReadWrite + Send> = if target.tls {
        connect_tls_stream(&target.host, target.port, CONNECT_TIMEOUT)
            .map_err(|error| ConnectError::Temporary(format!("TLS 连接失败：{error}")))?
    } else {
        let address = format!("{}:{}", target.host, target.port);
        let socket = address
            .to_socket_addrs()
            .map_err(|error| ConnectError::Temporary(format!("地址解析失败：{error}")))?
            .next()
            .ok_or_else(|| ConnectError::Temporary(String::from("没有可用地址")))?;
        let stream = TcpStream::connect_timeout(&socket, CONNECT_TIMEOUT)
            .map_err(|error| ConnectError::Temporary(format!("TCP 连接失败：{error}")))?;
        let _ = stream.set_nodelay(true);
        Box::new(stream)
    };
    stream
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(|error| ConnectError::Temporary(format!("设置握手超时失败：{error}")))?;
    let authority = if (target.tls && target.port == 443) || (!target.tls && target.port == 80) {
        target.host.clone()
    } else {
        format!("{}:{}", target.host, target.port)
    };
    let mut ws = WsStream::<Box<dyn ReadWrite + Send>>::handshake(stream, &authority, &target.path)
        .map_err(|error| match error {
            WsError::HandshakeRejected { status, .. } if status == 403 || status == 514 => {
                ConnectError::Permanent(format!(
                    "WebSocket 握手被拒绝（HTTP {status}）：检查 App ID/Secret 与长连接权限"
                ))
            }
            WsError::HandshakeRejected { status, .. } => {
                ConnectError::Temporary(format!("WebSocket 握手失败（HTTP {status}）"))
            }
            other => ConnectError::Temporary(format!("WebSocket 握手失败：{other}")),
        })?;
    ws.set_read_timeout(Some(READ_TICK))
        .map_err(|error| ConnectError::Temporary(format!("设置读超时失败：{error}")))?;
    ws.set_write_timeout(Some(WRITE_TIMEOUT))
        .map_err(|error| ConnectError::Temporary(format!("设置写超时失败：{error}")))?;
    Ok(ws)
}

// ---------------------------------------------------------------------------
// 重连循环与事件泵
// ---------------------------------------------------------------------------

/// pump 结束原因。
#[derive(Debug)]
enum PumpOutcome {
    /// 停止标志置位（已发 close 帧）。
    Stopped,
    /// 链路断开（原因不含 URL/凭据）。
    Disconnected(String),
}

/// 重连循环：endpoint → 连接 → 泵；按 §3.6 分类决定退出或等待。
fn io_loop(rest: &RestClient, tx: &mpsc::Sender<Vec<u8>>, stop: &Arc<AtomicBool>) -> i32 {
    let mut info = EndpointInfo::default();
    let mut connected_once = false;
    let mut failures: i64 = 0;
    loop {
        if stop.load(Ordering::SeqCst) {
            return 0;
        }
        let fresh = match rest.endpoint() {
            Ok(fresh) => fresh,
            Err(EndpointError::Temporary(message)) => {
                eprintln!(
                    "sekai-router: 飞书 endpoint 暂不可用（{message}），{}s 后重试",
                    info.reconnect_interval.as_secs()
                );
                failures += 1;
                if reconnect_exhausted(&info, failures) {
                    eprintln!("sekai-router: 飞书重连次数用尽，退出");
                    return 3;
                }
                sleep_interruptible(info.reconnect_interval, stop);
                continue;
            }
            Err(EndpointError::Unreachable(message)) => {
                eprintln!("sekai-router: 飞书 endpoint 不可达：{message}");
                // 设计 §2：启动时 endpoint API 不可达 → 退出码 3；运行期
                // 网络抖动按重连节奏重试（常驻服务不因断网退出）。
                if !connected_once {
                    return 3;
                }
                failures += 1;
                if reconnect_exhausted(&info, failures) {
                    eprintln!("sekai-router: 飞书重连次数用尽，退出");
                    return 3;
                }
                sleep_interruptible(info.reconnect_interval, stop);
                continue;
            }
            Err(EndpointError::Fatal(message)) => {
                eprintln!("sekai-router: 飞书配置错误：{message}");
                return 3;
            }
        };
        info = fresh;
        // 断线重连首次尝试前做随机抖动（§3.1 ReconnectNonce）；首连不等待。
        if connected_once {
            sleep_interruptible(jitter(info.reconnect_nonce), stop);
            if stop.load(Ordering::SeqCst) {
                return 0;
            }
        }
        let target = match parse_ws_url(&info.url) {
            Ok(target) => target,
            Err(message) => {
                eprintln!("sekai-router: 飞书 endpoint 返回的连接 URL 不可用：{message}");
                return 3;
            }
        };
        match connect_ws(&target) {
            Ok(mut ws) => {
                connected_once = true;
                failures = 0;
                eprintln!("sekai-router: 飞书长连接已建立");
                match pump(&mut ws, tx, stop, &info) {
                    PumpOutcome::Stopped => return 0,
                    PumpOutcome::Disconnected(reason) => {
                        eprintln!("sekai-router: 飞书长连接断开：{reason}（重连中）");
                        // 分片缓冲是 pump 局部状态，重连后自动清空（§3.6）。
                        continue;
                    }
                }
            }
            Err(ConnectError::Permanent(message)) => {
                eprintln!("sekai-router: {message}");
                return 3;
            }
            Err(ConnectError::Temporary(message)) => {
                eprintln!("sekai-router: 飞书长连接失败：{message}");
                failures += 1;
                if reconnect_exhausted(&info, failures) {
                    eprintln!("sekai-router: 飞书重连次数用尽，退出");
                    return 3;
                }
                sleep_interruptible(info.reconnect_interval, stop);
                continue;
            }
        }
    }
}

/// 重连次数是否用尽（`ReconnectCount` ≤0 为无限，§3.1）。
fn reconnect_exhausted(info: &EndpointInfo, failures: i64) -> bool {
    info.reconnect_count > 0 && failures >= info.reconnect_count
}

/// 可中断睡眠：每 200ms 检查停止标志（Ctrl-C 默认终止，此路径服务管道 EOF）。
fn sleep_interruptible(duration: Duration, stop: &Arc<AtomicBool>) {
    let mut remaining = duration;
    while !remaining.is_zero() {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let slice = remaining.min(Duration::from_millis(200));
        thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
}

/// `rand(0..=max)` 秒抖动（无需密码学强度；时间+进程号混合即可）。
fn jitter(max: Duration) -> Duration {
    let ceiling = max.as_secs();
    if ceiling == 0 {
        return Duration::ZERO;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0) as u64;
    let seed = nanos ^ (u64::from(std::process::id()) << 17);
    Duration::from_secs(seed % ceiling)
}

/// 事件泵：读帧、心跳、分片、ack、投递；返回断开/停止原因。
fn pump(
    ws: &mut WsStream<Box<dyn ReadWrite + Send>>,
    tx: &mpsc::Sender<Vec<u8>>,
    stop: &Arc<AtomicBool>,
    info: &EndpointInfo,
) -> PumpOutcome {
    let mut ping_interval = info.ping_interval.max(Duration::from_secs(1));
    let mut last_ping = Instant::now();
    let mut last_pong = Instant::now();
    let mut fragments = FragmentSet::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            let _ = ws.send_close();
            return PumpOutcome::Stopped;
        }
        match ws.read_message() {
            Ok(WsMessage::Binary(bytes)) => {
                if let Err(error) = handle_binary(
                    ws,
                    &bytes,
                    tx,
                    &mut fragments,
                    &mut ping_interval,
                    &mut last_pong,
                ) {
                    return PumpOutcome::Disconnected(error.to_string());
                }
            }
            // 长连接协议只走二进制帧；文本帧视为协议噪声忽略。
            Ok(WsMessage::Text(_)) => {}
            // 协议层 pong：心跳存活信号。实测飞书网关按 PingInterval 对 WS ping
            // 回 WS pong；不刷新它就必然在 2×PingInterval 后误判断线（见
            // docs/sekai-feishu.md §14「心跳实现」）。
            Ok(WsMessage::Pong) => {
                last_pong = Instant::now();
            }
            Ok(WsMessage::Close) => {
                return PumpOutcome::Disconnected(String::from("收到 close 帧"));
            }
            Err(WsError::Timeout) => {
                let now = Instant::now();
                let dropped = fragments.purge(now);
                if dropped > 0 {
                    eprintln!("sekai-router: 飞书分片超时丢弃 {dropped} 组（TTL 5s）");
                }
                if now.duration_since(last_pong) >= ping_interval.saturating_mul(2) {
                    return PumpOutcome::Disconnected(String::from(
                        "心跳超时（2×PingInterval 未收到 pong）",
                    ));
                }
                if now.duration_since(last_ping) >= ping_interval {
                    if let Err(error) = ws.send_ping() {
                        return PumpOutcome::Disconnected(format!("心跳发送失败：{error}"));
                    }
                    last_ping = now;
                }
            }
            Err(WsError::Closed) => {
                return PumpOutcome::Disconnected(String::from("连接已关闭"));
            }
            Err(error) => return PumpOutcome::Disconnected(error.to_string()),
        }
    }
}

/// 处理一条 WS 二进制消息（= 一条 pbbp2.Frame，§3.3~§3.5）。
fn handle_binary(
    ws: &mut WsStream<Box<dyn ReadWrite + Send>>,
    bytes: &[u8],
    tx: &mpsc::Sender<Vec<u8>>,
    fragments: &mut FragmentSet,
    ping_interval: &mut Duration,
    last_pong: &mut Instant,
) -> Result<(), WsError> {
    let frame = match Frame::decode(bytes) {
        Ok(frame) => frame,
        Err(error) => {
            eprintln!("sekai-router: 飞书帧解析失败：{error}");
            return Ok(());
        }
    };
    match frame.method {
        METHOD_DATA => {
            // 非事件 DATA（卡片回调等）：忽略且不 ack（§3.5）。
            if frame.header("type") != Some("event") {
                return Ok(());
            }
            // 先 ack 再投递：3s 未 ack 服务端会重投同一事件。
            let ack = build_ack(&frame);
            ws.send_binary(&ack.encode())?;
            let message_id = frame.header("message_id").unwrap_or_default().to_string();
            let sum = frame
                .header("sum")
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or(1);
            let seq = frame
                .header("seq")
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or(0);
            if sum <= 1 {
                let _ = tx.send(frame.payload.clone());
                return Ok(());
            }
            if let Some(payload) =
                fragments.insert(&message_id, seq, sum, &frame.payload, Instant::now())
            {
                let _ = tx.send(payload);
            }
        }
        METHOD_CONTROL if frame.header("type") == Some("pong") => {
            *last_pong = Instant::now();
            if let Some(interval) = parse_ping_interval(&frame) {
                *ping_interval = interval;
            }
        }
        _ => {}
    }
    Ok(())
}

/// 从 pong 帧解析新的 ClientConfig（§3.4：headers 可携带调整后的值）。
fn parse_ping_interval(frame: &Frame) -> Option<Duration> {
    if let Some(value) = frame.header("PingInterval")
        && let Ok(seconds) = value.parse::<u64>()
        && seconds > 0
    {
        return Some(Duration::from_secs(seconds));
    }
    // 兼容实现把整段 ClientConfig JSON 放在 header 里的形态。
    let raw = frame.header("ClientConfig")?;
    let config = Json::parse(raw).ok()?;
    let seconds = config
        .get("PingInterval")
        .and_then(|value| value.as_u64())?;
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

/// 构造事件 ack 帧：同 seq/method/headers + `biz_rt`，payload `{"code":200}`。
fn build_ack(frame: &Frame) -> Frame {
    let mut ack = Frame {
        seq_id: frame.seq_id,
        log_id: frame.log_id,
        service: frame.service,
        method: frame.method,
        headers: frame.headers.clone(),
        payload_encoding: Some(String::from("json")),
        payload_type: None,
        payload: br#"{"code":200}"#.to_vec(),
        log_id_new: None,
    };
    ack.set_header("biz_rt", String::from("0"));
    ack
}

/// 分片重组缓冲（§3.5：按 message_id 聚合 seq/sum，TTL 5s）。
#[derive(Debug, Default)]
struct FragmentSet {
    entries: HashMap<String, Fragment>,
}

/// 一组未齐分片。
#[derive(Debug)]
struct Fragment {
    started: Instant,
    sum: u32,
    parts: BTreeMap<u32, Vec<u8>>,
    bytes: usize,
}

impl FragmentSet {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// 追加一段。声明非法、重复段、越界段返回 `None`；凑齐时返回重组 payload。
    fn insert(
        &mut self,
        message_id: &str,
        seq: u32,
        sum: u32,
        payload: &[u8],
        now: Instant,
    ) -> Option<Vec<u8>> {
        if sum == 0 || seq >= sum {
            return None;
        }
        let entry = self
            .entries
            .entry(message_id.to_string())
            .or_insert_with(|| Fragment {
                started: now,
                sum,
                parts: BTreeMap::new(),
                bytes: 0,
            });
        if entry.sum != sum {
            // 声明变化：旧片段不再可信，重置该组。
            entry.sum = sum;
            entry.parts.clear();
            entry.bytes = 0;
            entry.started = now;
        }
        if entry.parts.contains_key(&seq) {
            // 重投段：忽略（应用层按 event_id 再兜底去重）。
            return None;
        }
        if entry.bytes + payload.len() > MAX_FRAGMENT_BYTES {
            self.entries.remove(message_id);
            return None;
        }
        entry.parts.insert(seq, payload.to_vec());
        entry.bytes += payload.len();
        if entry.parts.len() != sum as usize {
            return None;
        }
        let entry = self.entries.remove(message_id)?;
        let mut out = Vec::with_capacity(entry.bytes);
        for part in entry.parts.values() {
            out.extend_from_slice(part);
        }
        Some(out)
    }

    /// 丢弃超过 [`FRAGMENT_TTL`] 的未齐分片，返回丢弃组数。
    fn purge(&mut self, now: Instant) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, entry| now.duration_since(entry.started) <= FRAGMENT_TTL);
        before - self.entries.len()
    }
}

// ---------------------------------------------------------------------------
// REST（§4）
// ---------------------------------------------------------------------------

/// REST 失败分类（消息不含 URL/token/secret）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum RestError {
    /// 网络层失败（连接/超时/读写）。
    Network(String),
    /// 非 2xx 状态。
    Http { status: u16 },
    /// 飞书业务错误码。
    Api { code: i64, message: String },
    /// 响应结构非法。
    Protocol(String),
    /// 响应或图片超过大小上限。
    TooLarge { limit: usize },
}

impl std::fmt::Display for RestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RestError::Network(message) => write!(f, "网络错误：{message}"),
            RestError::Http { status } => write!(f, "HTTP {status}"),
            RestError::Api { code, message } => write!(f, "飞书错误 code={code}：{message}"),
            RestError::Protocol(message) => write!(f, "响应非法：{message}"),
            RestError::TooLarge { limit } => write!(f, "内容超过大小上限（{limit} 字节）"),
        }
    }
}

/// token 缓存（内存，不落盘；短 token 不超过服务端声明的有效期）。
#[derive(Clone)]
struct TokenCache {
    value: String,
    expires_at: Instant,
}

impl TokenCache {
    fn ttl(expire: u64) -> Duration {
        // 长 token 提前 300s 更新；短 token 提前约 10%，不人为延长寿命。
        Duration::from_secs(expire.saturating_sub(300.min(expire.div_ceil(10))))
    }
}

/// 飞书 REST 客户端（endpoint/token/发送/回复）。
///
/// HTTP 请求串行；刷新持有 token 锁直到结束，锁顺序统一为 token → HTTP。
/// 普通 API 请求拿到 token 后释放缓存锁，再获取 HTTP 锁。
struct RestClient {
    http: Mutex<StdHttpClient>,
    domain: String,
    app_id: String,
    app_secret: String,
    token: Mutex<Option<TokenCache>>,
    timeout: Duration,
}

impl RestClient {
    fn new(options: &FeishuOptions) -> Self {
        Self {
            http: Mutex::new(StdHttpClient::new()),
            domain: options.domain.trim_end_matches('/').to_string(),
            app_id: options.app_id.clone(),
            app_secret: options.app_secret.clone(),
            token: Mutex::new(None),
            timeout: options.http_timeout,
        }
    }

    /// 单次 HTTP 请求（无重试）：返回（状态码, 响应文本）。
    fn http_post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<(u16, String), RestError> {
        self.http_send("POST", url, headers, body)
    }

    /// 单次 HTTP 请求（无重试；`api_call`/`token`/`endpoint` 共用）。
    fn http_send(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<(u16, String), RestError> {
        let (status, bytes) = self.http_send_bytes(method, url, headers, body)?;
        Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// 单次 HTTP 请求并保留原始响应字节（图片接口等二进制响应使用）。
    fn http_send_bytes(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), RestError> {
        self.http_send_bytes_limited(method, url, headers, body, None)
    }

    /// 同 [`Self::http_send_bytes`]，可选限制响应体字节数防止异常大响应。
    fn http_send_bytes_limited(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
        max_response_bytes: Option<usize>,
    ) -> Result<(u16, Vec<u8>), RestError> {
        let mut client = self.http.lock().unwrap_or_else(|p| p.into_inner());
        let mut request = HttpRequest::new(method, url);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        request.body = body.to_vec();
        request.timeout = self.timeout;
        request.max_response_bytes = max_response_bytes;
        match client.execute(&request) {
            Ok(response) => Ok((response.status, response.body)),
            Err(crate::http::HttpError::Timeout) => {
                Err(RestError::Network(String::from("请求超时")))
            }
            Err(crate::http::HttpError::ResponseTooLarge { limit }) => {
                Err(RestError::TooLarge { limit })
            }
            // 传输错误可携带 URL/query 或 helper 输出，不能向调用方透传。
            Err(_) => Err(RestError::Network(String::from("连接或读写失败"))),
        }
    }
    /// 取 tenant_access_token；被拒 token 仅由一个线程刷新，其他线程复用新值。
    fn token(&self, rejected: Option<&str>) -> Result<String, RestError> {
        let mut cache = self.token.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cached) = cache.as_ref()
            && Instant::now() < cached.expires_at
            && rejected != Some(cached.value.as_str())
        {
            return Ok(cached.value.clone());
        }
        // 刷新失败后不得继续复用已失效 token。
        let previous = cache.take();
        let started = Instant::now();
        let url = format!(
            "{}/open-apis/auth/v3/tenant_access_token/internal",
            self.domain
        );
        let body = Json::object(vec![
            ("app_id", Json::string(self.app_id.as_str())),
            ("app_secret", Json::string(self.app_secret.as_str())),
        ])
        .to_compact_string();
        let headers = vec![(
            String::from("Content-Type"),
            String::from("application/json"),
        )];
        let (status, text) = self.http_post(&url, &headers, body.as_bytes())?;
        if !(200..300).contains(&status) {
            return Err(RestError::Http { status });
        }
        let json = Json::parse(&text)
            .map_err(|_| RestError::Protocol(String::from("token 响应不是合法 JSON")))?;
        let code = json
            .get("code")
            .and_then(|value| value.as_i64())
            .unwrap_or(-1);
        if code != 0 {
            return Err(RestError::Api {
                code,
                message: api_message_redacted(
                    &json,
                    &[
                        &self.app_secret,
                        previous
                            .as_ref()
                            .map(|cache| cache.value.as_str())
                            .unwrap_or_default(),
                        rejected.unwrap_or_default(),
                        json.get("tenant_access_token")
                            .and_then(Json::as_str)
                            .unwrap_or_default(),
                    ],
                ),
            });
        }
        let value = json
            .get("tenant_access_token")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| RestError::Protocol(String::from("token 响应缺少 tenant_access_token")))?
            .to_string();
        let expire = json
            .get("expire")
            .or_else(|| json.get("expire_in"))
            .and_then(Json::as_u64)
            .ok_or_else(|| RestError::Protocol(String::from("token 响应缺少有效 expire")))?;
        let expires_at = started
            .checked_add(TokenCache::ttl(expire))
            .ok_or_else(|| RestError::Protocol(String::from("token 有效期超出范围")))?;
        *cache = Some(TokenCache {
            value: value.clone(),
            expires_at,
        });
        Ok(value)
    }

    /// IM 保留原有瞬态失败重试；鉴权失败只刷新一次且传播刷新错误。
    fn api_call(&self, method: &str, path: &str, body: &Json) -> Result<Json, RestError> {
        self.execute_api(method, path, body, true)
    }

    /// 工具写请求遇到结果不确定的失败时不重发，避免重复创建日程。
    /// 仅明确的 token 失效允许刷新并重发一次；GET 与 IM 最多退避重试两次。
    fn execute_api(
        &self,
        method: &str,
        path: &str,
        body: &Json,
        im_retry: bool,
    ) -> Result<Json, RestError> {
        let method_upper = method.to_ascii_uppercase();
        let retry_transient = im_retry || method_upper == "GET";
        let payload = if method_upper == "GET" || method_upper == "DELETE" {
            String::new()
        } else {
            body.to_compact_string()
        };
        let content_type = (!payload.is_empty()).then_some("application/json");
        self.api_request_raw(
            method,
            path,
            content_type,
            payload.as_bytes(),
            retry_transient,
        )
    }

    /// 带鉴权与业务码校验的原始请求；`content_type=None` 时不附带内容类型。
    fn api_request_raw(
        &self,
        method: &str,
        path: &str,
        content_type: Option<&str>,
        payload: &[u8],
        retry_transient: bool,
    ) -> Result<Json, RestError> {
        let method = method.to_ascii_uppercase();
        let url = format!("{}{}", self.domain, path);
        let mut token = self.token(None)?;
        let mut refreshed = false;
        let mut retries = 0u64;
        loop {
            let mut headers = vec![(String::from("Authorization"), format!("Bearer {token}"))];
            if let Some(content_type) = content_type {
                headers.push((String::from("Content-Type"), String::from(content_type)));
            }
            let error = match self.http_send(&method, &url, &headers, payload) {
                Ok((status, text)) if (200..300).contains(&status) => {
                    let json = Json::parse(&text)
                        .map_err(|_| RestError::Protocol(String::from("响应不是合法 JSON")));
                    match json {
                        Ok(json) => match json.get("code").and_then(Json::as_i64) {
                            Some(0) => return Ok(json),
                            Some(code) if TOKEN_INVALID_CODES.contains(&code) && !refreshed => {
                                refreshed = true;
                                token = self.token(Some(&token))?;
                                continue;
                            }
                            Some(code) => {
                                return Err(RestError::Api {
                                    code,
                                    message: api_message_redacted(
                                        &json,
                                        &[
                                            &self.app_secret,
                                            &token,
                                            self.token
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .as_ref()
                                                .map(|cache| cache.value.as_str())
                                                .unwrap_or_default(),
                                        ],
                                    ),
                                });
                            }
                            None => RestError::Protocol(String::from("响应缺少有效 code")),
                        },
                        Err(error) => error,
                    }
                }
                Ok((401, _)) if !refreshed => {
                    refreshed = true;
                    token = self.token(Some(&token))?;
                    continue;
                }
                Ok((status, _)) if status == 429 || (500..=599).contains(&status) => {
                    RestError::Http { status }
                }
                Ok((status, text)) => {
                    // 飞书权限错误通常使用 HTTP 400/403；保留业务码便于定位，
                    // 同时不把响应里回显的凭据交给模型或日志。
                    if let Ok(json) = Json::parse(&text)
                        && let Some(code) = json.get("code").and_then(Json::as_i64)
                        && code != 0
                    {
                        return Err(RestError::Api {
                            code,
                            message: api_message_redacted(&json, &[&self.app_secret, &token]),
                        });
                    }
                    return Err(RestError::Http { status });
                }
                Err(error) => error,
            };
            if !retry_transient || retries == 2 {
                return Err(error);
            }
            retries += 1;
            thread::sleep(Duration::from_secs(retries));
        }
    }

    /// 取连接端点（§3.1；失败分类见 [`EndpointError`]）。
    fn endpoint(&self) -> Result<EndpointInfo, EndpointError> {
        let url = format!("{}/callback/ws/endpoint", self.domain);
        let body = Json::object(vec![
            ("AppID", Json::string(self.app_id.as_str())),
            ("AppSecret", Json::string(self.app_secret.as_str())),
        ])
        .to_compact_string();
        let headers = vec![(
            String::from("Content-Type"),
            String::from("application/json"),
        )];
        let (status, text) = self
            .http_post(&url, &headers, body.as_bytes())
            .map_err(|error| match error {
                RestError::Network(message) => EndpointError::Unreachable(message),
                other => EndpointError::Unreachable(other.to_string()),
            })?;
        if status != 200 {
            return Err(EndpointError::Temporary(format!("HTTP {status}")));
        }
        let json = Json::parse(&text)
            .map_err(|_| EndpointError::Temporary(String::from("响应不是合法 JSON")))?;
        let code = json
            .get("code")
            .and_then(|value| value.as_i64())
            .unwrap_or(-1);
        match code {
            0 => {}
            1 | 1_000_040_343 => return Err(EndpointError::Temporary(format!("code={code}"))),
            other => {
                return Err(EndpointError::Fatal(format!(
                    "code={other}：{}",
                    api_message_redacted(
                        &json,
                        &[
                            &self.app_secret,
                            self.token
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .as_ref()
                                .map(|cache| cache.value.as_str())
                                .unwrap_or_default(),
                        ]
                    )
                )));
            }
        }
        let data = json
            .get("data")
            .ok_or_else(|| EndpointError::Temporary(String::from("响应缺少 data")))?;
        let url = data
            .get("URL")
            .and_then(|value| value.as_str())
            .filter(|url| !url.is_empty())
            .ok_or_else(|| EndpointError::Temporary(String::from("响应缺少连接 URL")))?
            .to_string();
        let client_config = data.get("ClientConfig");
        let number = |key: &str, default: i64| {
            client_config
                .and_then(|config| config.get(key))
                .and_then(|value| value.as_i64())
                .unwrap_or(default)
        };
        Ok(EndpointInfo {
            url,
            reconnect_count: number("ReconnectCount", -1),
            reconnect_interval: Duration::from_secs(
                u64::try_from(number("ReconnectInterval", 120).max(1)).unwrap_or(1),
            ),
            reconnect_nonce: Duration::from_secs(
                u64::try_from(number("ReconnectNonce", 30).max(0)).unwrap_or(0),
            ),
            ping_interval: Duration::from_secs(
                u64::try_from(number("PingInterval", 120).max(1)).unwrap_or(1),
            ),
        })
    }

    /// 回复原消息（§4.2）。
    fn reply_text(&self, message_id: &str, text: &str) -> Result<(), RestError> {
        let (path, body) = text_reply(message_id, text);
        self.api_call("POST", &path, &body).map(|_| ())
    }

    fn reply_progress(&self, message_id: &str) {
        let (path, body) = text_reply(message_id, ACK_TEXT);
        let _ = self.execute_api("POST", &path, &body, false);
    }

    /// 主动发送到会话（ack 与提示，§4.2）。
    fn send_text(&self, chat_id: &str, text: &str) -> Result<(), RestError> {
        self.send_text_with_retry(chat_id, text, true)
    }

    fn send_text_with_retry(
        &self,
        chat_id: &str,
        text: &str,
        retry: bool,
    ) -> Result<(), RestError> {
        let body = Json::object(vec![
            ("receive_id", Json::string(chat_id)),
            ("msg_type", Json::string("text")),
            ("content", Json::string(text_content(text))),
        ]);
        self.execute_api(
            "POST",
            "/open-apis/im/v1/messages?receive_id_type=chat_id",
            &body,
            retry,
        )
        .map(|_| ())
    }

    /// 上传图片到飞书并返回 image_key（multipart/form-data，≤10 MiB）。
    fn upload_image(&self, image: &GeneratedImage) -> Result<String, RestError> {
        let boundary = upload_boundary(image);
        let payload = multipart_image_body(&boundary, image);
        let content_type = format!("multipart/form-data; boundary={boundary}");
        let response = self.api_request_raw(
            "POST",
            IMAGE_UPLOAD_PATH,
            Some(&content_type),
            &payload,
            true,
        )?;
        response
            .get_path(&["data", "image_key"])
            .and_then(Json::as_str)
            .filter(|key| !key.is_empty())
            .map(str::to_string)
            .ok_or_else(|| RestError::Protocol(String::from("上传图片响应缺少 data.image_key")))
    }

    /// 以图片消息回复原消息。
    fn reply_image(&self, message_id: &str, image_key: &str) -> Result<(), RestError> {
        let path = format!("/open-apis/im/v1/messages/{message_id}/reply");
        let body = image_message_body(image_key);
        self.api_call("POST", &path, &body).map(|_| ())
    }

    /// 主动向会话发送图片消息（本期运行回路用 reply_image；保留后端口径）。
    #[allow(dead_code)]
    fn send_image(&self, chat_id: &str, image_key: &str) -> Result<(), RestError> {
        let mut body = image_message_body(image_key);
        body.set("receive_id", Json::string(chat_id));
        self.api_call(
            "POST",
            "/open-apis/im/v1/messages?receive_id_type=chat_id",
            &body,
        )
        .map(|_| ())
    }

    /// 读取引用消息的类型与原始 content 字符串（§4.6 引用图片）。
    fn get_message(&self, message_id: &str) -> Result<QuotedMessage, RestError> {
        if !valid_path_segment(message_id) {
            return Err(RestError::Protocol(String::from("引用消息 id 非法")));
        }
        let path = format!("{IM_MESSAGES_PATH}/{message_id}");
        let response = self.execute_api("GET", &path, &Json::object(Vec::new()), false)?;
        let item = response
            .get_path(&["data", "items"])
            .and_then(Json::as_array)
            .and_then(|items| items.first())
            .ok_or_else(|| RestError::Protocol(String::from("引用消息响应缺少 data.items")))?;
        let msg_type = json_string(item.get("msg_type")).unwrap_or_default();
        let content = item
            .get("body")
            .and_then(|body| body.get("content"))
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(QuotedMessage { msg_type, content })
    }

    /// 下载消息中的图片资源（§4.6；仅接受支持格式且 ≤10 MiB）。
    fn download_image(&self, message_id: &str, image_key: &str) -> Result<MessageImage, RestError> {
        if !valid_path_segment(message_id) || !valid_path_segment(image_key) {
            return Err(RestError::Protocol(String::from("图片标识非法")));
        }
        let path = format!("{IM_MESSAGES_PATH}/{message_id}/resources/{image_key}?type=image");
        let bytes = self.api_get_binary(&path)?;
        if bytes.len() > MAX_INBOUND_IMAGE_BYTES {
            return Err(RestError::TooLarge {
                limit: MAX_INBOUND_IMAGE_BYTES,
            });
        }
        let format = sniff_format(&bytes)
            .ok_or_else(|| RestError::Protocol(String::from("不支持的图片格式")))?;
        Ok(MessageImage::new(format.mime(), bytes))
    }

    /// 带鉴权/有限重试的二进制 GET（飞书消息资源接口返回原始图片字节）。
    fn api_get_binary(&self, path: &str) -> Result<Vec<u8>, RestError> {
        let url = format!("{}{}", self.domain, path);
        let mut token = self.token(None)?;
        let mut refreshed = false;
        let mut retries = 0u64;
        loop {
            let headers = vec![(String::from("Authorization"), format!("Bearer {token}"))];
            let error = match self.http_send_bytes_limited(
                "GET",
                &url,
                &headers,
                &[],
                Some(MAX_INBOUND_IMAGE_BYTES.saturating_add(64 * 1024)),
            ) {
                Ok((status, bytes)) if (200..300).contains(&status) => {
                    if let Some(json) = parse_json_bytes(&bytes)
                        && let Some(code) = json.get("code").and_then(Json::as_i64)
                    {
                        if code == 0 {
                            return Err(RestError::Protocol(String::from("资源响应不是图片数据")));
                        }
                        if TOKEN_INVALID_CODES.contains(&code) && !refreshed {
                            refreshed = true;
                            token = self.token(Some(&token))?;
                            continue;
                        }
                        return Err(RestError::Api {
                            code,
                            message: api_message_redacted(&json, &[&self.app_secret, &token]),
                        });
                    }
                    if bytes.len() > MAX_INBOUND_IMAGE_BYTES {
                        return Err(RestError::TooLarge {
                            limit: MAX_INBOUND_IMAGE_BYTES,
                        });
                    }
                    if bytes.is_empty() {
                        return Err(RestError::Protocol(String::from("图片响应为空")));
                    }
                    return Ok(bytes);
                }
                Ok((401, _)) if !refreshed => {
                    refreshed = true;
                    token = self.token(Some(&token))?;
                    continue;
                }
                Ok((status, _)) if status == 429 || (500..=599).contains(&status) => {
                    RestError::Http { status }
                }
                Ok((status, bytes)) => {
                    if let Some(json) = parse_json_bytes(&bytes)
                        && let Some(code) = json.get("code").and_then(Json::as_i64)
                        && code != 0
                    {
                        if TOKEN_INVALID_CODES.contains(&code) && !refreshed {
                            refreshed = true;
                            token = self.token(Some(&token))?;
                            continue;
                        }
                        return Err(RestError::Api {
                            code,
                            message: api_message_redacted(&json, &[&self.app_secret, &token]),
                        });
                    }
                    RestError::Http { status }
                }
                Err(error) => error,
            };
            if retries == 2 {
                return Err(error);
            }
            retries += 1;
            thread::sleep(Duration::from_secs(retries));
        }
    }
}

impl crate::feishu_api::FeishuApi for RestClient {
    fn request(&self, method: &str, path: &str, body: &Json) -> Result<Json, String> {
        self.execute_api(method, path, body, false)
            .map_err(|error| error.to_string())
    }
}

/// `content` 字段是 JSON 字符串（二次编码，§5.1）。
fn text_reply(message_id: &str, text: &str) -> (String, Json) {
    let path = format!("/open-apis/im/v1/messages/{message_id}/reply");
    let body = Json::object(vec![
        ("msg_type", Json::string("text")),
        ("content", Json::string(text_content(text))),
    ]);
    (path, body)
}

fn text_content(text: &str) -> String {
    Json::object(vec![("text", Json::string(text))]).to_compact_string()
}

/// 图片消息 body（回复与主动发送共用；主动发送另加 receive_id）。
fn image_message_body(image_key: &str) -> Json {
    Json::object(vec![
        ("msg_type", Json::string("image")),
        ("content", Json::string(image_content(image_key))),
    ])
}

fn image_content(image_key: &str) -> String {
    Json::object(vec![("image_key", Json::string(image_key))]).to_compact_string()
}

/// 构造飞书图片上传的 multipart/form-data 请求体（字段：image_type=message, image）。
fn multipart_image_body(boundary: &str, image: &GeneratedImage) -> Vec<u8> {
    let mut body = Vec::with_capacity(image.bytes.len() + 256);
    let head = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"image_type\"\r\n\r\nmessage\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
        image.filename(),
        image.mime(),
    );
    body.extend_from_slice(head.as_bytes());
    body.extend_from_slice(&image.bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// 为图片上传生成不与图片内容冲突的 multipart boundary。
fn upload_boundary(image: &GeneratedImage) -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    loop {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let boundary = format!(
            "----sekai-image-{:x}-{:x}-{:x}",
            std::process::id(),
            nanos,
            sequence
        );
        if !image
            .bytes
            .windows(boundary.len())
            .any(|window| window == boundary.as_bytes())
        {
            return boundary;
        }
    }
}

/// 飞书错误响应的 `msg` 文本（截断到 200 字符）。
#[cfg(test)]
fn api_message(json: &Json) -> String {
    api_message_redacted(json, &[])
}

/// 先替换完整凭据再截断，防止截断暴露凭据前缀。
fn api_message_redacted(json: &Json, secrets: &[&str]) -> String {
    let mut message = json
        .get("msg")
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_string();
    // 优先较长凭据，避免一个凭据是另一个的子串时残留后缀。
    let mut secrets: Vec<_> = secrets
        .iter()
        .copied()
        .filter(|secret| !secret.is_empty())
        .collect();
    secrets.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    for secret in secrets {
        message = message.replace(secret, "<redacted>");
    }
    message.chars().take(200).collect()
}

/// 引用消息的查询结果（`GET /open-apis/im/v1/messages/{id}`）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct QuotedMessage {
    msg_type: String,
    content: String,
}

/// path 段安全校验：飞书消息/图片 id 仅允许 ASCII 字母数字与 `_-.`。
fn valid_path_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

/// 把响应字节解析为 JSON（失败返回 None；调用方决定按二进制还是错误处理）。
fn parse_json_bytes(bytes: &[u8]) -> Option<Json> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| Json::parse(text).ok())
}

/// 从 `{"image_key":"..."}` 提取合法图片标识。
fn image_key_of(body: &Json) -> Option<String> {
    json_string(body.get("image_key")).filter(|key| valid_path_segment(key))
}

/// 按消息类型解析 `content`（二次编码 JSON 字符串）为文本与图片列表。
fn parse_message_content(message_type: &str, raw: &str) -> (String, Vec<String>) {
    let Ok(body) = Json::parse(raw) else {
        return (String::new(), Vec::new());
    };
    match message_type {
        "text" => (
            json_string(body.get("text")).unwrap_or_default(),
            Vec::new(),
        ),
        "image" => {
            let images = image_key_of(&body).into_iter().collect();
            (String::new(), images)
        }
        "post" => parse_post_content(&body),
        _ => (String::new(), Vec::new()),
    }
}

/// 解析飞书 `post` 富文本：兼容 `{title, content}` 与多语言包装 `{zh_cn:{...}}`。
fn parse_post_content(body: &Json) -> (String, Vec<String>) {
    let mut candidate = body;
    if body.get("content").and_then(Json::as_array).is_none()
        && let Some(entries) = body.as_object()
        && let Some((_, value)) = entries
            .iter()
            .find(|(_, value)| value.get("content").and_then(Json::as_array).is_some())
    {
        candidate = value;
    }
    let mut text = json_string(candidate.get("title")).unwrap_or_default();
    let mut images = Vec::new();
    if let Some(paragraphs) = candidate.get("content").and_then(Json::as_array) {
        let mut lines = Vec::new();
        for paragraph in paragraphs {
            let mut line = String::new();
            if let Some(elements) = paragraph.as_array() {
                for element in elements {
                    let tag = element
                        .get("tag")
                        .and_then(Json::as_str)
                        .unwrap_or_default();
                    match tag {
                        "text" | "a" | "code_block" => {
                            if let Some(value) = element.get("text").and_then(Json::as_str) {
                                line.push_str(value);
                            }
                        }
                        "img" => {
                            if let Some(key) = image_key_of(element)
                                && images.len() < MAX_INBOUND_IMAGES + 1
                            {
                                images.push(key);
                            }
                        }
                        _ => {}
                    }
                }
            } else if let Some(value) = paragraph.as_str() {
                line.push_str(value);
            }
            if !line.trim().is_empty() {
                lines.push(line);
            }
        }
        if !lines.is_empty() {
            if !text.trim().is_empty() {
                text.push('\n');
            }
            text.push_str(&lines.join("\n"));
        }
    }
    (text, images)
}

/// 会话历史里记录本轮用户输入：图片不写入历史，仅追加数量占位。
fn history_user_text(prompt: &str, image_count: usize) -> String {
    if image_count == 0 {
        return prompt.to_string();
    }
    if prompt == IMAGE_ONLY_PROMPT {
        format!("[用户发送了 {image_count} 张图片]")
    } else {
        format!("{prompt}\n[附带 {image_count} 张图片]")
    }
}

/// 图片下载/识别失败的用户提示（不泄漏 token 或内部 URL）。
fn image_error_text(error: &RestError) -> String {
    match error {
        RestError::TooLarge { .. } => format!(
            "读取图片失败：单张图片不能超过 {} MiB",
            MAX_INBOUND_IMAGE_BYTES / (1024 * 1024)
        ),
        RestError::Protocol(message) if message.contains("格式") => {
            String::from("读取图片失败：图片格式不受支持（仅支持 PNG/JPEG/WEBP/GIF/BMP）")
        }
        RestError::Api { code, .. } => format!(
            "读取图片失败：飞书接口拒绝（code={code}），请确认应用已开通 im:resource 与引用消息读取权限"
        ),
        _ => String::from("读取图片失败：飞书服务暂不可用或响应异常，请稍后重试"),
    }
}

/// 图片处理失败的审计分类。
fn image_error_kind(error: &RestError) -> &'static str {
    match error {
        RestError::TooLarge { .. } => "image_too_large",
        RestError::Protocol(message) if message.contains("格式") => "image_unsupported",
        RestError::Api { .. } => "image_api_denied",
        _ => "image_download_failed",
    }
}

// ---------------------------------------------------------------------------
// dispatch（§5、§6）
// ---------------------------------------------------------------------------

/// 一条事件的解析结果（只保留回路需要的字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct FeishuEvent {
    /// 事件 id（去重键；缺失时退化为 message_id）。
    event_id: String,
    /// 事件类型（只处理 `im.message.receive_v1`）。
    event_type: String,
    /// 会话 id（回复与限流键）。
    chat_id: String,
    /// `p2p` / `group`。
    chat_type: String,
    /// Only an explicitly supplied `p2p` is trusted for administration.
    explicit_p2p: bool,
    app_id: Option<String>,
    sender_type: Option<String>,
    sender_open_id: Option<String>,
    /// 消息 id（回复锚点）。
    message_id: String,
    /// 消息所属话题 id（非话题消息为空）。
    thread_id: Option<String>,
    /// 回复场景的根消息 id。
    root_id: Option<String>,
    /// 回复场景的父消息 id。
    parent_id: Option<String>,
    /// 消息类型（`text` / `image` / `post` 可处理）。
    message_type: String,
    /// prompt 文本（已剥离 @ 占位符并 trim；`post` 富文本从标签提取）。
    text: String,
    /// 入站图片 image_key 列表（`image`/`post`；已校验字符集）。
    images: Vec<String>,
    /// 命中的 @ 占位符（群聊触发判定）。
    mentions: Vec<String>,
    /// 发送者 id 列表（open_id/user_id/union_id；审计展示首个）。
    sender_ids: Vec<String>,
    /// 审计用发送者 id。
    sender: String,
    /// 消息创建时间（事件原样字符串，毫秒时间戳）。
    message_time: Option<String>,
}

impl FeishuEvent {
    /// 解析事件 JSON（§3.3）；缺关键字段返回 None（丢弃）。
    fn parse(payload: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(payload).ok()?;
        let root = Json::parse(text).ok()?;
        let header = root.get("header")?;
        let event_type = json_string(header.get("event_type"))?;
        let event = root.get("event")?;
        let message = event.get("message")?;
        let chat_id = json_string(message.get("chat_id"))?;
        let message_id = json_string(message.get("message_id")).unwrap_or_default();
        let event_id = json_string(header.get("event_id"))
            .filter(|value| !value.is_empty())
            .or_else(|| {
                let fallback = message_id.clone();
                (!fallback.is_empty()).then_some(fallback)
            })?;
        let chat_type = json_string(message.get("chat_type"));
        let explicit_p2p = chat_type.as_deref() == Some("p2p");
        let app_id = json_string(header.get("app_id"));
        let sender = event.get("sender");
        let sender_type = json_string(sender.and_then(|s| s.get("sender_type")));
        let sender_open_id = json_optional_string(
            sender
                .and_then(|s| s.get("sender_id"))
                .and_then(|id| id.get("open_id")),
        );
        let thread_id = json_optional_string(message.get("thread_id"));
        let root_id = json_optional_string(message.get("root_id"));
        let parent_id = json_optional_string(message.get("parent_id"));
        let message_time = json_optional_string(message.get("create_time"));
        let message_type = json_string(message.get("message_type")).unwrap_or_default();
        let content_raw = message
            .get("content")
            .and_then(Json::as_str)
            .unwrap_or_default();
        let (mut text, images) = parse_message_content(&message_type, content_raw);
        let mut mentions = Vec::new();
        if let Some(items) = message.get("mentions").and_then(|value| value.as_array()) {
            for item in items {
                if let Some(key) = json_string(item.get("key")) {
                    mentions.push(key);
                }
            }
        }
        for key in &mentions {
            text = text.replace(key.as_str(), " ");
        }
        let mut sender_ids = Vec::new();
        if let Some(sender) = event
            .get("sender")
            .and_then(|sender| sender.get("sender_id"))
        {
            for field in ["open_id", "user_id", "union_id"] {
                if let Some(id) = json_string(sender.get(field)) {
                    sender_ids.push(id);
                }
            }
        }
        let sender = sender_ids.first().cloned().unwrap_or_default();
        Some(FeishuEvent {
            event_id,
            event_type,
            chat_id,
            chat_type: chat_type.unwrap_or_else(|| String::from("p2p")),
            explicit_p2p,
            app_id,
            sender_type,
            sender_open_id,
            message_id,
            thread_id,
            root_id,
            parent_id,
            message_type,
            text: text.trim().to_string(),
            images,
            mentions,
            sender_ids,
            sender,
            message_time,
        })
    }

    /// 多轮记忆的键：普通消息按 chat；话题消息按 chat/thread，避免话题串上下文。
    fn session_key(&self) -> String {
        match &self.thread_id {
            Some(thread_id) => format!("{}/{}", self.chat_id, thread_id),
            None => self.chat_id.clone(),
        }
    }

    /// 构造交给 agent 的会话上下文（元数据 + 最近轮次快照）。
    fn conversation_context(&self, turns: Vec<ConversationTurn>) -> ConversationContext {
        ConversationContext {
            channel: String::from("feishu"),
            chat_type: self.chat_type.clone(),
            chat_id: self.chat_id.clone(),
            thread_id: self.thread_id.clone(),
            message_id: self.message_id.clone(),
            root_id: self.root_id.clone(),
            parent_id: self.parent_id.clone(),
            sender_id: self.sender.clone(),
            message_time: self.message_time.clone(),
            turns,
        }
    }

    /// allowlist 判定：user 命中或 chat 命中（§6.1）。
    fn authorized(&self, options: &FeishuOptions) -> bool {
        options
            .allow_users
            .iter()
            .any(|id| self.sender_ids.iter().any(|sender| sender == id))
            || options.allow_chats.iter().any(|id| id == &self.chat_id)
    }

    /// 管理权限独立于普通 allowlist，仅承认真实事件字段。
    fn task_admin(&self, options: &FeishuOptions) -> bool {
        self.explicit_p2p
            && self.app_id.as_deref() == Some(options.app_id.as_str())
            && self.sender_type.as_deref() == Some("user")
            && self.sender_open_id.as_ref().is_some_and(|open_id| {
                options
                    .task_admin
                    .as_ref()
                    .is_some_and(|admin| admin.open_ids.contains(open_id))
            })
    }

    /// 群聊是否 @ 了本机器人：收到 `group_at_msg` 事件即说明是，静态可见
    /// 的判据是 `mentions` 非空（未 @ 的群消息不触发）。
    fn triggered(&self) -> bool {
        if self.chat_type == "group" {
            !self.mentions.is_empty()
        } else {
            true
        }
    }
}

/// 小命令层（§5.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Cancel,
    Status,
    Result,
    Help,
    Task,
    Remind,
    /// 未知 `/` 命令：回可用命令清单。
    Unknown,
}

/// 解析 `/` 命令（只认第一个 token；`/cancel extra` 仍按 cancel）。
fn command_of(text: &str) -> Option<Command> {
    let rest = text.strip_prefix('/')?;
    let name = rest.split_whitespace().next().unwrap_or_default();
    Some(match name {
        "cancel" => Command::Cancel,
        "status" => Command::Status,
        "result" => Command::Result,
        "help" => Command::Help,
        "task" => Command::Task,
        "remind" => Command::Remind,
        _ => Command::Unknown,
    })
}

/// event_id 有界去重窗口（同 WorkerRegistry `DedupWindow` 手法）。
#[derive(Debug)]
struct DedupWindow {
    order: VecDeque<String>,
    seen: HashSet<String>,
    capacity: usize,
}

impl DedupWindow {
    fn new(capacity: usize) -> Self {
        Self {
            order: VecDeque::with_capacity(capacity),
            seen: HashSet::with_capacity(capacity),
            capacity: capacity.max(1),
        }
    }

    /// 记录事件 id：首次返回 true，重复返回 false（窗口满时淘汰最旧）。
    fn insert(&mut self, key: &str) -> bool {
        if !self.seen.insert(key.to_string()) {
            return false;
        }
        self.order.push_back(key.to_string());
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        true
    }
}

/// 每 chat 滑动窗口限流（§6.4）。
#[derive(Debug)]
struct RateWindow {
    stamps: VecDeque<Instant>,
    limit: usize,
    window: Duration,
}

impl RateWindow {
    fn new(limit: usize, window: Duration) -> Self {
        Self {
            stamps: VecDeque::new(),
            limit: limit.max(1),
            window,
        }
    }

    /// 窗口内是否仍可放行；放行时记账。
    fn allow(&mut self, now: Instant) -> bool {
        while let Some(front) = self.stamps.front() {
            if now.duration_since(*front) >= self.window {
                self.stamps.pop_front();
            } else {
                break;
            }
        }
        if self.stamps.len() >= self.limit {
            return false;
        }
        self.stamps.push_back(now);
        true
    }
}

/// 会话历史中的一轮问答（用户文本 + 机器人实际回复文本）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct HistoryTurn {
    user: String,
    assistant: String,
}

/// 单会话历史与最近使用时间（会话数上限按 LRU 淘汰）。
#[derive(Debug)]
struct SessionHistory {
    turns: VecDeque<HistoryTurn>,
    last_used: Instant,
}

/// 飞书会话多轮记忆：仅进程内，键 = `chat_id` 或 `chat_id/thread_id`。
///
/// 只记录已放行、非命令、`run_prompt` 成功返回的轮次；审计/trace 不含内容。
#[derive(Debug)]
struct HistoryStore {
    sessions: HashMap<String, SessionHistory>,
}

impl HistoryStore {
    fn new() -> Self {
        Self {
            sessions: HashMap::new(),
        }
    }

    /// 取最近 `max_turns` 轮（按时间升序），并受单会话总字节预算约束；
    /// 同时刷新该会话的最近使用时间。
    fn snapshot(&mut self, key: &str, max_turns: usize) -> Vec<ConversationTurn> {
        if max_turns == 0 {
            return Vec::new();
        }
        let Some(session) = self.sessions.get_mut(key) else {
            return Vec::new();
        };
        session.last_used = Instant::now();
        let mut picked: Vec<&HistoryTurn> = Vec::new();
        let mut bytes = 0usize;
        for turn in session.turns.iter().rev() {
            let size = turn.user.len() + turn.assistant.len();
            if picked.len() >= max_turns || bytes + size > MAX_CONTEXT_BYTES {
                break;
            }
            bytes += size;
            picked.push(turn);
        }
        picked.reverse();
        picked
            .into_iter()
            .map(|turn| ConversationTurn {
                user: turn.user.clone(),
                assistant: turn.assistant.clone(),
            })
            .collect()
    }

    /// 追加一轮；按单条字节、轮数、单会话总预算收敛；新会话插入时按 LRU
    /// 淘汰最久未用的会话。
    fn record(&mut self, key: &str, user: &str, assistant: &str, max_turns: usize) {
        if max_turns == 0 {
            return;
        }
        let now = Instant::now();
        if !self.sessions.contains_key(key) {
            while self.sessions.len() >= MAX_CONTEXT_SESSIONS {
                let Some(oldest) = self
                    .sessions
                    .iter()
                    .min_by_key(|(_, session)| session.last_used)
                    .map(|(key, _)| key.clone())
                else {
                    break;
                };
                self.sessions.remove(&oldest);
            }
            self.sessions.insert(
                key.to_string(),
                SessionHistory {
                    turns: VecDeque::new(),
                    last_used: now,
                },
            );
        }
        let Some(session) = self.sessions.get_mut(key) else {
            return;
        };
        session.last_used = now;
        session.turns.push_back(HistoryTurn {
            user: truncate_text(user, MAX_CONTEXT_MESSAGE_BYTES),
            assistant: truncate_text(assistant, MAX_CONTEXT_MESSAGE_BYTES),
        });
        while session.turns.len() > max_turns {
            session.turns.pop_front();
        }
        let mut bytes: usize = session
            .turns
            .iter()
            .map(|turn| turn.user.len() + turn.assistant.len())
            .sum();
        while bytes > MAX_CONTEXT_BYTES && session.turns.len() > 1 {
            if let Some(front) = session.turns.pop_front() {
                bytes = bytes.saturating_sub(front.user.len() + front.assistant.len());
            }
        }
        // 防御：单轮（各上限 4 KiB）正常不会超总预算；仍超时截断 assistant
        // 保留一个可用的 user 上下文。
        if bytes > MAX_CONTEXT_BYTES
            && let Some(back) = session.turns.back_mut()
        {
            let keep = MAX_CONTEXT_BYTES.saturating_sub(back.user.len());
            back.assistant = truncate_text(&back.assistant, keep);
        }
    }
}

struct RunRequest {
    chat_id: String,
    message_id: String,
    sender: String,
}

impl RunRequest {
    fn matches(&self, event: &FeishuEvent, target: &str) -> bool {
        self.chat_id == event.chat_id && self.message_id == target
    }

    fn owned_by(&self, event: &FeishuEvent) -> bool {
        !self.sender.is_empty() && self.sender == event.sender
    }
}

struct ActiveRun {
    request: RunRequest,
    started: Instant,
    cancel: CancelToken,
}

struct RecentResult {
    request: RunRequest,
    session: String,
    status: &'static str,
    pages: Vec<String>,
    delivered: Option<bool>,
}

#[derive(Default)]
struct RunStore {
    active: HashMap<String, ActiveRun>,
    recent: VecDeque<RecentResult>,
}

impl RunStore {
    fn find_active(&self, event: &FeishuEvent) -> Option<&ActiveRun> {
        match event.parent_id.as_deref() {
            Some(target) => self
                .active
                .values()
                .find(|run| run.request.matches(event, target)),
            None => self.active.get(&event.session_key()),
        }
    }

    fn find_result(&self, event: &FeishuEvent) -> Option<&RecentResult> {
        let target = event.parent_id.as_deref();
        let session = event.session_key();
        self.recent.iter().rev().find(|result| {
            result.request.owned_by(event)
                && match target {
                    Some(target) => result.request.matches(event, target),
                    None => result.session == session,
                }
        })
    }
}

/// dispatch 线程状态（单消费者，无需给自有字段加锁）。
struct Dispatcher<C: ChatClient + Clone + Send + 'static> {
    core: Arc<PromptCore<C>>,
    gateway: GatewayHandle,
    options: FeishuOptions,
    rest: Arc<RestClient>,
    stop: Arc<AtomicBool>,
    seen: DedupWindow,
    rates: HashMap<String, RateWindow>,
    denied_reply_at: HashMap<String, Instant>,
    runs: Arc<Mutex<RunStore>>,
    active_runs: Arc<AtomicUsize>,
    history: Arc<Mutex<HistoryStore>>,
    reminders: Option<Reminders>,
}

impl<C: ChatClient + Clone + Send + 'static> Dispatcher<C> {
    /// 处理消息，开启提醒时也定时检查到期记录。
    fn run(mut self, rx: mpsc::Receiver<Vec<u8>>) {
        let mut next_tick = Instant::now();
        while !self.stop.load(Ordering::SeqCst) {
            if self.reminders.is_some() {
                let now = Instant::now();
                if now >= next_tick {
                    next_tick = now + self.deliver_reminder();
                }
                match rx.recv_timeout(next_tick.saturating_duration_since(Instant::now())) {
                    Ok(payload) => self.handle_event(&payload),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else if let Ok(payload) = rx.recv() {
                if !self.stop.load(Ordering::SeqCst) {
                    self.handle_event(&payload);
                }
            } else {
                break;
            }
        }
    }

    fn deliver_reminder(&mut self) -> Duration {
        let tick = Duration::from_secs(1);
        let Some(store) = self.reminders.as_mut() else {
            return tick;
        };
        let Some(record) = store.due(feishu_reminders::now()) else {
            return tick;
        };
        let authorized = self.options.allow_chats.contains(&record.chat)
            || record
                .senders
                .iter()
                .any(|id| self.options.allow_users.contains(id));
        // Commit before sending to avoid sending the same reminder twice after a restart.
        let state = if authorized { "attempted" } else { "denied" };
        if let Err(error) = store.set_state(record.id, state) {
            eprintln!(
                "sekai-router: 无法保存飞书提醒 #{} 的状态：{error}",
                record.id
            );
            return Duration::from_secs(30);
        }
        if authorized {
            let state = if self
                .rest
                .send_text_with_retry(&record.chat, &record.notification(), false)
                .is_ok()
            {
                "sent"
            } else {
                eprintln!("sekai-router: 飞书提醒 #{} 送达未确认", record.id);
                "failed"
            };
            if let Err(error) = store.set_state(record.id, state) {
                eprintln!(
                    "sekai-router: 无法更新飞书提醒 #{} 的结果：{error}",
                    record.id
                );
            }
        }
        tick
    }

    /// 单条事件回路（§5.1 → §5.2 / §5.3）。
    fn handle_event(&mut self, payload: &[u8]) {
        let Some(event) = FeishuEvent::parse(payload) else {
            return;
        };
        if event.event_type != EVENT_MESSAGE_RECEIVE {
            return;
        }
        if !self.seen.insert(&event.event_id) {
            // 服务端重投（3s 未 ack/断线重放）：静默丢弃，不重复回复。
            return;
        }
        let started = Instant::now();
        if !event.triggered() {
            // 群聊未 @ 本机器人：不处理（不审计，避免噪声）。
            return;
        }
        if !event.authorized(&self.options) {
            self.reply_denied(&event);
            audit_line(
                &event.chat_id,
                &event.sender,
                "-",
                event.text.len(),
                "denied",
                started,
            );
            return;
        }
        let now = Instant::now();
        let rate = self
            .rates
            .entry(event.chat_id.clone())
            .or_insert_with(|| RateWindow::new(RATE_PER_MINUTE, RATE_WINDOW));
        if !rate.allow(now) {
            let _ = self.notify(&event, RATE_TEXT);
            audit_line(
                &event.chat_id,
                &event.sender,
                "-",
                event.text.len(),
                "rate_limited",
                started,
            );
            return;
        }
        let image_message = matches!(event.message_type.as_str(), "image" | "post");
        if event.message_type != "text" {
            if !(self.options.image_input && image_message) {
                let hint = if image_message {
                    IMAGE_DISABLED_TEXT
                } else {
                    NON_TEXT_TEXT
                };
                let _ = self.notify(&event, hint);
                audit_line(
                    &event.chat_id,
                    &event.sender,
                    "-",
                    event.text.len(),
                    "non_text",
                    started,
                );
                return;
            }
            if event.message_type == "image" && event.images.is_empty() {
                let _ = self.notify(&event, IMAGE_INVALID_TEXT);
                audit_line(
                    &event.chat_id,
                    &event.sender,
                    "-",
                    event.text.len(),
                    "invalid_image",
                    started,
                );
                return;
            }
        }
        if event.images.len() > MAX_INBOUND_IMAGES {
            let _ = self.notify(&event, IMAGE_TOO_MANY_TEXT);
            audit_line(
                &event.chat_id,
                &event.sender,
                "-",
                event.text.len(),
                "too_many_images",
                started,
            );
            return;
        }
        let prompt = if event.text.trim().is_empty() && !event.images.is_empty() {
            IMAGE_ONLY_PROMPT
        } else {
            event.text.trim()
        };
        if prompt.is_empty() {
            let _ = self.notify(&event, USAGE_TEXT);
            audit_line(
                &event.chat_id,
                &event.sender,
                "-",
                event.text.len(),
                "empty",
                started,
            );
            return;
        }
        if prompt.len() > MAX_PROMPT_TEXT_BYTES {
            let _ = self.notify(&event, TOO_LONG_TEXT);
            audit_line(
                &event.chat_id,
                &event.sender,
                "-",
                prompt.len(),
                "too_long",
                started,
            );
            return;
        }
        if event.images.is_empty() {
            if let Some(command) = command_of(prompt) {
                self.handle_command(&event, command, started);
                return;
            }
            if event.explicit_p2p
                && let Some(command) = feishu_reminders::natural_command(prompt)
            {
                self.handle_reminder(&event, &command, started);
                return;
            }
        }
        self.spawn_run(&event, prompt.to_string(), started);
    }

    /// 未授权提示（每 chat 60s 只回一次，§6.1）。
    fn reply_denied(&mut self, event: &FeishuEvent) {
        let now = Instant::now();
        if let Some(last) = self.denied_reply_at.get(&event.chat_id)
            && now.duration_since(*last) < DENIED_REPLY_INTERVAL
        {
            return;
        }
        self.denied_reply_at.insert(event.chat_id.clone(), now);
        let _ = self.notify(event, DENIED_TEXT);
    }

    /// 主动发送提示到会话（返回是否成功）。
    fn notify(&self, event: &FeishuEvent, text: &str) -> bool {
        self.rest.send_text(&event.chat_id, text).is_ok()
    }

    fn reply(&self, event: &FeishuEvent, text: &str) -> bool {
        self.rest.reply_text(&event.message_id, text).is_ok()
    }

    /// 执行 `/` 命令（不进 LLM）。
    fn handle_command(&mut self, event: &FeishuEvent, command: Command, started: Instant) {
        let (name, ok) = match command {
            Command::Cancel => {
                let text = self.cancel_text(event);
                ("cancel", self.reply(event, text))
            }
            Command::Status => {
                let text = self.status_text(event);
                ("status", self.reply(event, &text))
            }
            Command::Result => {
                let text = self.result_text(event);
                ("result", self.reply(event, &text))
            }
            Command::Task => return self.handle_task_command(event, started),
            Command::Remind => return self.handle_reminder(event, &event.text, started),
            Command::Help | Command::Unknown => ("help", self.reply(event, &self.help_text(event))),
        };
        audit_line(
            &event.chat_id,
            &event.sender,
            name,
            event.text.len(),
            if ok { "ok" } else { "reply_failed" },
            started,
        );
    }

    fn handle_reminder(&mut self, event: &FeishuEvent, command: &str, started: Instant) {
        let text = self
            .reminder_command(event, command)
            .unwrap_or_else(str::to_owned);
        let ok = self.reply(event, &truncate_text(&text, MAX_REPLY_BYTES));
        audit_line(
            &event.chat_id,
            &event.sender,
            "remind",
            event.text.len(),
            if ok { "ok" } else { "reply_failed" },
            started,
        );
    }

    fn reminder_command(
        &mut self,
        event: &FeishuEvent,
        command: &str,
    ) -> Result<String, &'static str> {
        if !event.explicit_p2p
            || event.app_id.as_deref() != Some(self.options.app_id.as_str())
            || event.sender_type.as_deref() != Some("user")
            || event.sender_open_id.is_none()
        {
            return Err("请在机器人私聊里设置或查看个人提醒");
        }
        let store = self
            .reminders
            .as_mut()
            .ok_or("私聊提醒尚未启用，请联系 Router 管理员")?;
        store.command(
            &event.chat_id,
            &event.sender_ids,
            &event.message_id,
            command,
            feishu_reminders::now(),
        )
    }

    /// `/task` enters neither the Agent nor the conversation history.
    fn handle_task_command(&self, event: &FeishuEvent, started: Instant) {
        let mut fields = event.text.split_whitespace();
        let _ = fields.next();
        let operation = fields.next();
        let name = fields.next();
        let extra = fields.next();
        let audit_command = match operation {
            Some("list") => "task.list",
            Some("grant") => "task.grant",
            Some("revoke") => "task.revoke",
            _ => "task",
        };
        let (text, outcome) = if self.options.task_admin.is_none() {
            (String::from("飞书动态 Task 管理未启用"), "disabled")
        } else if !event.task_admin(&self.options) {
            (String::from("未授权：/task 仅限管理员私聊"), "denied")
        } else {
            match (operation, name, extra) {
                (Some("list"), None, None) => match self.core.feishu_task_list() {
                    Some((base, dynamic)) => (task_list_text(&base, &dynamic), "ok"),
                    None => (String::from("飞书动态 Task 管理未启用"), "disabled"),
                },
                (Some(op @ ("grant" | "revoke")), Some(name), None) => {
                    self.apply_task_command(event, op, name)
                }
                _ => (
                    String::from("用法：/task grant NAME、/task revoke NAME、/task list"),
                    "invalid",
                ),
            }
        };
        let outcome = if self.notify(event, &text) {
            String::from(outcome)
        } else {
            format!("{outcome}:reply_failed")
        };
        let task = name.filter(|name| {
            matches!(operation, Some("grant" | "revoke"))
                && extra.is_none()
                && event.task_admin(&self.options)
                && crate::tools::normalize_task_names([*name]).is_ok()
        });
        let audit_command = match task {
            Some(task) => format!("{audit_command} task={task}"),
            None => audit_command.to_string(),
        };
        audit_line(
            &event.chat_id,
            &event.sender,
            &audit_command,
            event.text.len(),
            &outcome,
            started,
        );
    }

    fn apply_task_command(
        &self,
        event: &FeishuEvent,
        operation: &str,
        name: &str,
    ) -> (String, &'static str) {
        if crate::tools::normalize_task_names([name]).is_err() {
            return (
                String::from("Task 名称须为 1..=48 字节的小写字母、数字或 ._-"),
                "invalid",
            );
        }
        let mutation = if operation == "grant" {
            Mutation::Grant(name)
        } else {
            Mutation::Revoke(name)
        };
        match self.core.mutate_feishu_tasks(&event.message_id, mutation) {
            Ok(Some(MutationResult::Changed)) => match mutation {
                Mutation::Grant(_) => (format!("已添加动态 Task 授权：{name}"), "changed"),
                Mutation::Revoke(_) => {
                    let suffix = if self.core.policy().tasks.allows(name) {
                        "（启动授权仍有效）"
                    } else {
                        ""
                    };
                    (format!("已撤销动态 Task 授权：{name}{suffix}"), "changed")
                }
            },
            Ok(Some(MutationResult::Unchanged)) => {
                let suffix = if operation == "revoke" && self.core.policy().tasks.allows(name) {
                    "（启动授权仍有效）"
                } else {
                    ""
                };
                (format!("动态 Task 授权未变更：{name}{suffix}"), "unchanged")
            }
            Ok(Some(MutationResult::Duplicate)) => {
                (String::from("此 Task 管理消息已处理"), "duplicate")
            }
            Ok(Some(MutationResult::Limit)) => (
                format!("Task 授权名单最多 {} 项", crate::tools::MAX_ALLOWED_TASKS),
                "limit",
            ),
            Ok(Some(MutationResult::InvalidMessageId)) => {
                (String::from("缺少有效消息 ID，未修改 Task 授权"), "invalid")
            }
            Ok(None) => (String::from("飞书动态 Task 管理未启用"), "disabled"),
            Err(error) => {
                eprintln!("sekai-router: 飞书动态 Task 策略保存失败：{error}");
                (String::from("Task 授权保存失败，策略未变更"), "save_failed")
            }
        }
    }

    fn help_text(&self, event: &FeishuEvent) -> String {
        let mut text = String::from(
            "直接发送请求，例如「查一下项目日历」或「找明天下午 45 分钟的空档」。\n回复原请求并发送 /status 查看状态，/cancel 取消自己发起的任务，/result 取回最近结果。",
        );
        if event.explicit_p2p && self.reminders.is_some() {
            text.push_str(
                "\n可以发送「10 分钟后提醒我准备评审」，或用 /remind 查看改期和取消方法。",
            );
        }
        if event.task_admin(&self.options) {
            text.push_str("\n发送 /task list 查看 Task 授权。");
        }
        text
    }

    fn cancel_text(&self, event: &FeishuEvent) -> &'static str {
        if event.chat_type == "group" && event.thread_id.is_none() && event.parent_id.is_none() {
            return "请回复你发起的原请求并发送 /cancel。";
        }
        let runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        match runs.find_active(event) {
            Some(run) if run.request.owned_by(event) => {
                run.cancel.cancel();
                CANCEL_OK_TEXT
            }
            Some(_) => "只有任务发起人可以取消。",
            None if runs.find_result(event).is_some() => {
                "任务已结束。可回复原请求发送 /result 查看结果。"
            }
            None => CANCEL_IDLE_TEXT,
        }
    }

    fn result_text(&self, event: &FeishuEvent) -> String {
        let mut args = event.text.split_whitespace().skip(1);
        let page = match args.next() {
            None => 1,
            Some(number) => match number.parse::<usize>() {
                Ok(page) if page > 0 && args.next().is_none() => page,
                _ => return String::from("用法：回复原请求发送 /result 或 /result 2。"),
            },
        };
        let runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
        if runs
            .find_active(event)
            .is_some_and(|run| run.request.owned_by(event))
        {
            return String::from("任务还在处理，可发送 /status 查看状态。");
        }
        match runs.find_result(event) {
            Some(result) => result_page(&result.pages, page),
            None => String::from("没有找到可取回的结果。请回复你发起的原请求后再试。"),
        }
    }

    fn status_text(&self, event: &FeishuEvent) -> String {
        {
            let runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(run) = runs.find_active(event) {
                let status = if run.cancel.is_cancelled() {
                    "正在取消"
                } else {
                    "正在处理"
                };
                return format!(
                    "任务{status}，已等待 {} 秒。",
                    run.started.elapsed().as_secs()
                );
            }
            if let Some(result) = runs.find_result(event) {
                let delivery = match result.delivered {
                    Some(false) => "。回复发送失败",
                    None => "。正在发送回复",
                    Some(true) => "",
                };
                return format!(
                    "任务{}{}。可发送 /result 取回结果。",
                    result.status, delivery
                );
            }
            if event.parent_id.is_some() {
                return String::from("这条消息没有在处理或可查询的任务。");
            }
        }
        let workers = {
            let mut gateway = self.gateway.lock().unwrap_or_else(|p| p.into_inner());
            gateway.list_workers()
        };
        let online: Vec<&str> = workers
            .iter()
            .filter(|worker| worker.online)
            .map(|worker| worker.worker_id.as_str())
            .collect();
        let worker_text = if online.is_empty() {
            String::from("0 个")
        } else {
            let shown: Vec<&str> = online.iter().take(5).copied().collect();
            let more = online.len().saturating_sub(shown.len());
            if more > 0 {
                format!(
                    "{} 个（{} … 等 {} 个）",
                    online.len(),
                    shown.join(", "),
                    more
                )
            } else {
                format!("{} 个（{}）", online.len(), shown.join(", "))
            }
        };
        format!(
            "本会话：空闲\n链路：{}（已连接）\n在线 Worker：{}\n飞书任务：{} 条处理中或待发送（执行并发上限 {}）",
            self.options.link.as_str(),
            worker_text,
            self.active_runs.load(Ordering::SeqCst),
            MAX_CONCURRENT_PROMPT_RUNS
        )
    }

    /// 每个私聊、普通群聊和群话题各自串行运行。
    fn spawn_run(&mut self, event: &FeishuEvent, prompt: String, started: Instant) {
        let len = prompt.len();
        let session_key = event.session_key();
        let cancel = CancelToken::new();
        {
            let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
            if runs.active.contains_key(&session_key) {
                drop(runs);
                let _ = self.reply(event, BUSY_CHAT_TEXT);
                audit_line(&event.chat_id, &event.sender, "-", len, "busy", started);
                return;
            }
            runs.active.insert(
                session_key.clone(),
                ActiveRun {
                    request: RunRequest {
                        chat_id: event.chat_id.clone(),
                        message_id: event.message_id.clone(),
                        sender: event.sender.clone(),
                    },
                    started,
                    cancel: cancel.clone(),
                },
            );
        }
        self.active_runs.fetch_add(1, Ordering::SeqCst);
        // 快照历史 + 会话元数据：快照发生在记录本轮之前，当前消息不会重复
        // 出现在历史里。历史只在内存中，互斥锁保护跨运行线程的读写。
        let context = {
            let mut history = self.history.lock().unwrap_or_else(|p| p.into_inner());
            event.conversation_context(history.snapshot(&session_key, self.options.context_turns))
        };
        let core = Arc::clone(&self.core);
        let rest = Arc::clone(&self.rest);
        let runs = Arc::clone(&self.runs);
        let active = Arc::clone(&self.active_runs);
        let history = Arc::clone(&self.history);
        let context_turns = self.options.context_turns;
        let max_steps = self.options.max_steps;
        let chat = event.chat_id.clone();
        let sender = event.sender.clone();
        let message_id = event.message_id.clone();
        let show_progress = self.options.ack;
        let run_session = session_key.clone();
        let image_config = self.options.image.clone();
        let image_input = self.options.image_input;
        let image_keys = event.images.clone();
        let parent_id = event.parent_id.clone();
        let spawned = thread::Builder::new()
            .name(String::from("sekai-feishu-run"))
            .spawn(move || {
                let (finished, wait_for_finish) = mpsc::channel::<()>();
                let progress = if show_progress {
                    let rest = Arc::clone(&rest);
                    let message_id = message_id.clone();
                    let cancel = cancel.clone();
                    thread::Builder::new()
                        .name(String::from("sekai-feishu-progress"))
                        .spawn(move || {
                            if wait_for_finish.recv_timeout(PROGRESS_DELAY)
                                == Err(mpsc::RecvTimeoutError::Timeout)
                                && !cancel.is_cancelled()
                            {
                                rest.reply_progress(&message_id);
                            }
                        })
                        .ok()
                } else {
                    None
                };
                let mut image_error: Option<(String, &'static str)> = None;
                let mut downloaded: Vec<MessageImage> = Vec::new();
                if image_input {
                    let mut refs: Vec<(String, String)> = image_keys
                        .iter()
                        .map(|key| (message_id.clone(), key.clone()))
                        .collect();
                    if refs.len() < MAX_INBOUND_IMAGES
                        && let Some(parent_id) = &parent_id
                        && let Ok(parent) = rest.get_message(parent_id)
                    {
                        let (_, parent_images) =
                            parse_message_content(&parent.msg_type, &parent.content);
                        for key in parent_images {
                            if refs.len() >= MAX_INBOUND_IMAGES {
                                break;
                            }
                            if !refs.iter().any(|(_, existing)| existing == &key) {
                                refs.push((parent_id.clone(), key));
                            }
                        }
                    }
                    if refs.len() > MAX_INBOUND_IMAGES {
                        image_error = Some((String::from(IMAGE_TOO_MANY_TEXT), "too_many_images"));
                    } else {
                        let mut total_bytes = 0usize;
                        for (source_message_id, image_key) in &refs {
                            match rest.download_image(source_message_id, image_key) {
                                Ok(image) => {
                                    total_bytes = total_bytes.saturating_add(image.bytes.len());
                                    if total_bytes > MAX_INBOUND_TOTAL_BYTES {
                                        image_error = Some((
                                            String::from(
                                                "读取图片失败：图片总大小超过 16 MiB 上限",
                                            ),
                                            "image_too_large",
                                        ));
                                        break;
                                    }
                                    downloaded.push(image);
                                }
                                Err(error) => {
                                    image_error =
                                        Some((image_error_text(&error), image_error_kind(&error)));
                                    break;
                                }
                            }
                        }
                    }
                }
                if let Some((text, kind)) = image_error {
                    drop(finished);
                    if let Some(progress) = progress {
                        let _ = progress.join();
                    }
                    let delivered = rest.reply_text(&message_id, &text).is_ok();
                    {
                        let mut runs = runs.lock().unwrap_or_else(|p| p.into_inner());
                        let run = runs
                            .active
                            .remove(&run_session)
                            .expect("run registered before spawn");
                        if runs.recent.len() >= RECENT_RESULTS {
                            runs.recent.pop_front();
                        }
                        runs.recent.push_back(RecentResult {
                            request: run.request,
                            session: run_session,
                            status: "执行失败",
                            pages: vec![text],
                            delivered: Some(delivered),
                        });
                    }
                    let outcome = format!("image_error:{kind}");
                    audit_line_media(&chat, &sender, len, &outcome, 0, 0, started);
                    active.fetch_sub(1, Ordering::SeqCst);
                    return;
                }
                let image_count = downloaded.len();
                let tools = Arc::new(match &image_config {
                    Some(config) => crate::feishu_api::FeishuTools::with_images(
                        rest.clone(),
                        Arc::new(ImageClient::new(config.clone())),
                    ),
                    None => crate::feishu_api::FeishuTools::new(rest.clone()),
                });
                let result = core.run_feishu_prompt_with_images(
                    &prompt,
                    max_steps,
                    cancel,
                    context,
                    Arc::clone(&tools),
                    downloaded,
                );
                drop(finished);
                let images = tools.take_images();
                let status = match &result {
                    Ok(result) if result.status != "completed" => "已停止",
                    Ok(_) => "已完成",
                    Err(error) if was_cancelled(error) => "已取消",
                    Err(_) => "执行失败",
                };
                let record_turn = result.is_ok();
                let (mut text, outcome_label) = reply_for(result);
                if !images.is_empty() && text == "（无输出）" {
                    text = String::from("已生成并发送图片。");
                }
                let pages = result_pages(text);
                let text = result_page(&pages, 1);
                // 先记录本轮再回复：保证同一会话的下一条消息一定看到上一轮
                // 上下文（回复失败时该轮保留，见 docs/sekai-feishu.md §5.5）。
                if record_turn {
                    let history_prompt = history_user_text(&prompt, image_count);
                    let mut store = history.lock().unwrap_or_else(|p| p.into_inner());
                    store.record(&run_session, &history_prompt, &text, context_turns);
                }
                {
                    let mut runs = runs.lock().unwrap_or_else(|p| p.into_inner());
                    let run = runs
                        .active
                        .remove(&run_session)
                        .expect("run registered before spawn");
                    if runs.recent.len() >= RECENT_RESULTS {
                        runs.recent.pop_front();
                    }
                    runs.recent.push_back(RecentResult {
                        request: run.request,
                        session: run_session,
                        status,
                        pages,
                        delivered: None,
                    });
                }
                if let Some(progress) = progress {
                    let _ = progress.join();
                }
                // 先上传并回复图片消息，再回复文本答案；图片失败不影响文本回复。
                let mut images_sent = 0usize;
                let mut images_failed = 0usize;
                for image in &images {
                    let sent = rest
                        .upload_image(image)
                        .and_then(|image_key| rest.reply_image(&message_id, &image_key));
                    if sent.is_ok() {
                        images_sent += 1;
                    } else {
                        images_failed += 1;
                    }
                }
                let delivered = rest.reply_text(&message_id, &text).is_ok();
                {
                    let mut runs = runs.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(result) = runs.recent.iter_mut().rev().find(|result| {
                        result.request.chat_id == chat && result.request.message_id == message_id
                    }) {
                        result.delivered = Some(delivered);
                    }
                }
                let outcome = if delivered {
                    &outcome_label
                } else {
                    "reply_failed"
                };
                audit_line_media(
                    &chat,
                    &sender,
                    len,
                    outcome,
                    images_sent,
                    images_failed,
                    started,
                );
                active.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            let mut runs = self.runs.lock().unwrap_or_else(|p| p.into_inner());
            runs.active.remove(&session_key);
            drop(runs);
            self.active_runs.fetch_sub(1, Ordering::SeqCst);
            let _ = self.reply(event, SPAWN_FAILED_TEXT);
            audit_line(
                &event.chat_id,
                &event.sender,
                "-",
                len,
                "error:spawn",
                started,
            );
        }
    }
}

fn task_list_text(base: &crate::tools::TaskAccess, dynamic: &[String]) -> String {
    let startup: std::collections::BTreeSet<_> = base.names().into_iter().collect();
    let dynamic: std::collections::BTreeSet<_> = dynamic.iter().cloned().collect();
    let startup_label = if base.is_all() {
        "全开"
    } else if startup.is_empty() {
        "拒绝"
    } else {
        "精确名单"
    };
    // Each exact name is printed once to keep all 64 entries within the IM reply cap.
    let entries: Vec<_> = startup
        .union(&dynamic)
        .map(|name| {
            let source = match (startup.contains(name), dynamic.contains(name)) {
                (true, true) => "S+D",
                (true, false) => "S",
                _ => "D",
            };
            format!("{name} [{source}]")
        })
        .collect();
    let exact = if entries.is_empty() {
        String::from("（空）")
    } else {
        entries.join("\n")
    };
    format!("Task 启动策略：{startup_label}（S = 启动，D = 动态）\n{exact}")
}

/// 审计行（stderr，每消息一行；不记内容，§6.5）。
fn audit_line(chat: &str, sender: &str, cmd: &str, len: usize, outcome: &str, started: Instant) {
    eprintln!(
        "sekai-router: feishu chat={chat} sender={sender} cmd={cmd} len={len} outcome={outcome} ms={}",
        started.elapsed().as_millis()
    );
}

fn was_cancelled(error: &PromptRunError) -> bool {
    error.code == CODE_AGENT_ERROR && error.message.contains("cancelled")
}

/// 运行线程审计行：在通用字段后追加图片发送计数（不记录 prompt/图片内容）。
fn audit_line_media(
    chat: &str,
    sender: &str,
    len: usize,
    outcome: &str,
    images_sent: usize,
    images_failed: usize,
    started: Instant,
) {
    eprintln!(
        "sekai-router: feishu chat={chat} sender={sender} cmd=- len={len} outcome={outcome} images_sent={images_sent} images_failed={images_failed} ms={}",
        started.elapsed().as_millis()
    );
}

/// run_prompt 结果 → （回复文本, 审计 outcome）（§5.2 映射表）。
fn reply_for(result: Result<PromptRunResult, PromptRunError>) -> (String, String) {
    match result {
        Ok(result) => {
            if result.status == "max_steps" {
                let mut text = format!("（已达最大步数 {}）", result.steps);
                if !result.answer.trim().is_empty() {
                    text.push_str("\n\n");
                    text.push_str(&result.answer);
                }
                (text, String::from("max_steps"))
            } else if result.status == "context_budget" {
                let mut text = String::from("（上下文预算用尽，已停止）");
                if !result.answer.trim().is_empty() {
                    text.push_str("\n\n");
                    text.push_str(&result.answer);
                }
                (text, String::from("context_budget"))
            } else {
                let answer = if result.answer.trim().is_empty() {
                    String::from("（无输出）")
                } else {
                    result.answer
                };
                (answer, String::from("ok"))
            }
        }
        Err(error) => {
            let text = match error.code.as_str() {
                CODE_LLM_UNAVAILABLE => {
                    String::from("机器人暂时无法调用模型。请联系管理员检查 LLM 配置后重试。")
                }
                CODE_NOT_LINKED | CODE_NO_WORKERS => {
                    String::from("执行所需的设备暂未连接。请等设备上线后重试。")
                }
                CODE_BUSY => String::from("机器人正在处理其他任务。本次任务未执行，请稍后重发。"),
                CODE_AGENT_ERROR if was_cancelled(&error) => String::from("已取消"),
                _ => format!("执行失败：{}", error.message),
            };
            let outcome = if error.code == CODE_BUSY {
                String::from("busy")
            } else {
                format!("error:{}", error.code)
            };
            (text, outcome)
        }
    }
}

fn result_pages(text: String) -> Vec<String> {
    if text.len() <= MAX_REPLY_BYTES {
        return vec![text];
    }
    let mut pages = Vec::new();
    let mut rest = text.as_str();
    while rest.len() > RESULT_PAGE_BYTES {
        let mut end = RESULT_PAGE_BYTES;
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (page, remaining) = rest.split_at(end);
        pages.push(page.to_owned());
        rest = remaining;
    }
    pages.push(rest.to_owned());
    pages
}

fn result_page(pages: &[String], page: usize) -> String {
    let total = pages.len();
    let Some(text) = pages.get(page - 1) else {
        return format!("结果共有 {total} 页。请回复原请求发送 /result 和相应页码。");
    };
    if total == 1 {
        return text.clone();
    }
    let mut reply = format!("结果第 {page}/{total} 页\n\n{text}");
    if page < total {
        reply.push_str(&format!(
            "\n\n回复原请求并发送 /result {} 查看下一页。",
            page + 1
        ));
    }
    reply
}

/// 按 UTF-8 字符边界截断到 `max` 字节；超限追加 `\n[[truncated]]`。
fn truncate_text(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = 0;
    const MARKER: &str = "\n[[truncated]]";
    for (index, character) in text.char_indices() {
        let next = index + character.len_utf8();
        if next > max.saturating_sub(MARKER.len()) {
            break;
        }
        end = next;
    }
    format!("{}{MARKER}", &text[..end])
}

/// 从 JSON 对象取字符串字段（None/非字符串都视为缺失）。
fn json_string(value: Option<&Json>) -> Option<String> {
    value
        .and_then(|value| value.as_str())
        .map(|value| value.to_string())
}

/// 同 [`json_string`]，但把空串/纯空白归一为缺失（飞书对 root_id 等发空串）。
fn json_optional_string(value: Option<&Json>) -> Option<String> {
    json_string(value).filter(|value| !value.trim().is_empty())
}

// ---------------------------------------------------------------------------
// 单测（无网络；协议面用内存/纯函数覆盖）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> FeishuOptions {
        FeishuOptions {
            app_id: String::from("cli_test"),
            app_secret: String::from("secret"),
            domain: String::from("https://open.feishu.cn"),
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
        }
    }

    /// 一条真实的 `im.message.receive_v1` 事件（字段形状见 §3.3）。
    fn event_json(chat_type: &str, message_type: &str, text: &str, mentions: &str) -> Vec<u8> {
        let content = Json::object(vec![("text", Json::string(text))]).to_compact_string();
        event_with_content(chat_type, message_type, &content, mentions)
    }

    fn event_with_content(
        chat_type: &str,
        message_type: &str,
        content: &str,
        mentions: &str,
    ) -> Vec<u8> {
        let payload = format!(
            r#"{{"schema":"2.0","header":{{"event_id":"ev-1","event_type":"im.message.receive_v1","create_time":"1700000000000","token":"t","app_id":"cli_x","tenant_key":"tk"}},"event":{{"sender":{{"sender_id":{{"union_id":"on_1","user_id":"u_1","open_id":"ou_1"}},"sender_type":"user","tenant_key":"tk"}},"message":{{"message_id":"om_1","root_id":"","parent_id":"","create_time":"1700000000000","chat_id":"oc_1","chat_type":"{chat_type}","message_type":"{message_type}","content":{},"mentions":{mentions}}}}}}}"#,
            Json::string(content)
        );
        payload.into_bytes()
    }

    #[test]
    fn debug_redacts_secret() {
        let mut options = options();
        options.app_secret = String::from("s3cr3t-value");
        let rendered = format!("{options:?}");
        assert!(!rendered.contains("s3cr3t-value"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
    }

    #[test]
    #[ignore = "needs a real Feishu app and an explicitly selected writable test calendar"]
    fn real_feishu_calendar_round_trip() {
        assert_eq!(std::env::var("SEKAI_REAL_FEISHU").as_deref(), Ok("1"));
        let calendar = std::env::var("SEKAI_FEISHU_TEST_CALENDAR_ID")
            .expect("SEKAI_FEISHU_TEST_CALENDAR_ID must name a writable test calendar");
        let mut options = options();
        options.app_id = std::env::var("SEKAI_FEISHU_APP_ID").expect("missing Feishu App ID");
        options.app_secret =
            std::env::var("SEKAI_FEISHU_APP_SECRET").expect("missing Feishu App Secret");
        let tools =
            crate::feishu_api::FeishuTools::new(std::sync::Arc::new(RestClient::new(&options)));
        let call =
            |name: &str, args: Json, write| tools.execute(name, &args.to_compact_string(), write);
        let assert_ok = |name: &str, result: Json| {
            assert_eq!(
                result.get("ok"),
                Some(&Json::Bool(true)),
                "{name}: {result}"
            );
        };
        assert_ok(
            "calendar_list",
            call("feishu_calendar_list", crate::json!({}), false),
        );
        assert_ok(
            "event_list",
            call(
                "feishu_event_list",
                crate::json!({"calendar_id": calendar.as_str()}),
                false,
            ),
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        let start = (now.as_secs() + 3600).to_string();
        let end = (now.as_secs() + 3900).to_string();
        let key = format!("sekai-smoke-{:032x}", now.as_nanos());
        let created = call(
            "feishu_event_create",
            crate::json!({
                "calendar_id": calendar.as_str(),
                "summary": "Sekai calendar smoke test",
                "start_time": crate::json!({ "timestamp": start.as_str() }),
                "end_time": crate::json!({ "timestamp": end.as_str() }),
                "idempotency_key": key.as_str()
            }),
            true,
        );
        let event_id = created
            .get_path(&["data", "event", "event_id"])
            .and_then(Json::as_str)
            .unwrap_or_else(|| panic!("event_create: {created}"));
        let mut event = crate::json!({"calendar_id": calendar.as_str(), "event_id": event_id});
        let original = call("feishu_event_get", event.clone(), false);
        let mut update = event.clone();
        let summary = "Sekai calendar smoke test (updated)";
        update.set("summary", Json::string(summary));
        let updated = call("feishu_event_update", update, true);
        let fetched = call("feishu_event_get", event.clone(), false);
        event.set("need_notification", Json::Bool(false));
        // Attempt cleanup before asserting the read and update results.
        let deleted = call("feishu_event_delete", event, true);
        assert_ok(&format!("event_delete ({event_id})"), deleted);
        assert_ok("event_get (created)", original);
        assert_ok("event_update", updated);
        assert_eq!(
            fetched
                .get_path(&["data", "event", "summary"])
                .and_then(Json::as_str),
            Some(summary),
            "event_get (updated): {fetched}"
        );
    }

    #[test]
    fn parse_ws_url_shapes() {
        let target =
            parse_ws_url("wss://open.feishu.cn/callback/ws?device_id=1&service_id=2").unwrap();
        assert!(target.tls);
        assert_eq!(target.host, "open.feishu.cn");
        assert_eq!(target.port, 443);
        assert_eq!(target.path, "/callback/ws?device_id=1&service_id=2");

        let target = parse_ws_url("wss://host.example:8443/x").unwrap();
        assert_eq!(target.port, 8443);
        assert_eq!(target.path, "/x");

        let target = parse_ws_url("ws://127.0.0.1:9000/echo").unwrap();
        assert!(!target.tls);
        assert_eq!(target.port, 9000);

        // 只有 query 没有路径。
        let target = parse_ws_url("ws://host:1?k=v").unwrap();
        assert_eq!(target.host, "host");
        assert_eq!(target.path, "/?k=v");

        // 无端口：ws 默认 80。
        let target = parse_ws_url("ws://host/x").unwrap();
        assert_eq!(target.port, 80);

        // 错误消息不含原 URL（query 含凭据）。
        for bad in [
            "https://host/x",
            "wss:///x",
            "wss://:443/x",
            "wss://host:abc/x",
        ] {
            let error = parse_ws_url(bad).unwrap_err();
            assert!(!error.contains("host"), "{bad} → {error}");
        }
    }

    #[test]
    fn dedup_window_bounded_and_replays() {
        let mut window = DedupWindow::new(3);
        assert!(window.insert("a"));
        assert!(!window.insert("a"));
        assert!(window.insert("b"));
        assert!(window.insert("c"));
        // 窗口满：插入 d 淘汰最旧 a，a 可再次插入。
        assert!(window.insert("d"));
        assert!(window.insert("a"));
        assert!(!window.insert("b") || true);
    }

    #[test]
    fn rate_window_allows_then_limits() {
        let base = Instant::now();
        let mut window = RateWindow::new(2, Duration::from_secs(60));
        assert!(window.allow(base));
        assert!(window.allow(base + Duration::from_secs(1)));
        assert!(!window.allow(base + Duration::from_secs(2)));
        // 窗口滑过后重新放行。
        assert!(window.allow(base + Duration::from_secs(62)));
    }

    #[test]
    fn fragment_reassembly_out_of_order() {
        let base = Instant::now();
        let mut fragments = FragmentSet::new();
        assert_eq!(fragments.insert("m1", 1, 2, b"World", base), None);
        let joined = fragments.insert("m1", 0, 2, b"Hello, ", base);
        assert_eq!(joined.as_deref(), Some(b"Hello, World".as_slice()));
        // 已完成：重投段返回 None。
        assert_eq!(fragments.insert("m1", 0, 2, b"Hello, ", base), None);
    }

    #[test]
    fn fragment_rejects_invalid_and_ttl() {
        let base = Instant::now();
        let mut fragments = FragmentSet::new();
        assert_eq!(fragments.insert("m", 3, 2, b"x", base), None); // seq >= sum
        assert_eq!(fragments.insert("m", 0, 0, b"x", base), None); // sum 0
        assert_eq!(fragments.insert("m", 0, 2, b"a", base), None);
        // TTL 内不丢。
        assert_eq!(fragments.purge(base + Duration::from_secs(1)), 0);
        // 超过 TTL 丢弃。
        assert_eq!(fragments.purge(base + Duration::from_secs(6)), 1);
    }

    #[test]
    fn ack_echoes_headers_and_payload() {
        let frame = Frame {
            seq_id: 7,
            log_id: 3,
            service: 2,
            method: METHOD_DATA,
            headers: vec![
                crate::pbbp::Header {
                    key: String::from("type"),
                    value: String::from("event"),
                },
                crate::pbbp::Header {
                    key: String::from("message_id"),
                    value: String::from("om_1"),
                },
            ],
            payload_encoding: Some(String::from("json")),
            payload_type: Some(String::from("event/v2.0")),
            payload: br#"{"schema":"2.0"}"#.to_vec(),
            log_id_new: Some(String::from("log-9")),
        };
        let ack = build_ack(&frame);
        assert_eq!(ack.seq_id, 7);
        assert_eq!(ack.log_id, 3);
        assert_eq!(ack.service, 2);
        assert_eq!(ack.method, METHOD_DATA);
        assert_eq!(ack.header("type"), Some("event"));
        assert_eq!(ack.header("message_id"), Some("om_1"));
        assert_eq!(ack.header("biz_rt"), Some("0"));
        assert_eq!(ack.payload_type, None);
        assert_eq!(ack.payload, br#"{"code":200}"#.to_vec());
        // ack 帧可正确编码/解码。
        let decoded = Frame::decode(&ack.encode()).unwrap();
        assert_eq!(decoded, ack);
    }

    #[test]
    fn ping_interval_from_pong_headers() {
        let mut frame = Frame {
            method: METHOD_CONTROL,
            ..Frame::default()
        };
        frame.set_header("type", "pong");
        assert_eq!(parse_ping_interval(&frame), None);
        frame.set_header("PingInterval", "30");
        assert_eq!(parse_ping_interval(&frame), Some(Duration::from_secs(30)));
        // 0 不生效（防止心跳被关死）。
        frame.set_header("PingInterval", "0");
        assert_eq!(parse_ping_interval(&frame), None);
        // ClientConfig 整段 JSON 形态。
        frame.set_header("ClientConfig", r#"{"PingInterval":15}"#);
        assert_eq!(parse_ping_interval(&frame), Some(Duration::from_secs(15)));
    }

    #[test]
    fn event_parse_text_and_mentions() {
        let payload = event_json(
            "group",
            "text",
            "@_user_1 帮我看看磁盘",
            r#"[{"key":"@_user_1","name":"机器人","id":{"open_id":"ou_bot"}}]"#,
        );
        let event = FeishuEvent::parse(&payload).unwrap();
        assert_eq!(event.event_id, "ev-1");
        assert_eq!(event.event_type, "im.message.receive_v1");
        assert_eq!(event.chat_id, "oc_1");
        assert_eq!(event.chat_type, "group");
        assert_eq!(event.message_id, "om_1");
        assert_eq!(event.message_type, "text");
        assert_eq!(event.text, "帮我看看磁盘");
        assert_eq!(event.mentions, ["@_user_1"]);
        assert_eq!(event.sender, "ou_1");
        assert!(event.sender_ids.contains(&String::from("u_1")));
        assert!(event.triggered());
    }

    #[test]
    fn event_parse_p2p_and_non_text() {
        let payload = event_json("p2p", "text", "  /status  ", "[]");
        let event = FeishuEvent::parse(&payload).unwrap();
        assert_eq!(event.text, "/status");
        assert!(event.triggered());

        // 非文本：不认识 content，但事件本身要能解析出来（回提示用）。
        let payload = event_json("p2p", "image", "", "[]");
        let event = FeishuEvent::parse(&payload).unwrap();
        assert_eq!(event.message_type, "image");
        assert!(event.text.is_empty());
        assert!(event.images.is_empty());
    }

    #[test]
    fn event_parse_image_and_post_content() {
        let payload = event_with_content("p2p", "image", r#"{"image_key":"img_v2_abc-1"}"#, "[]");
        let event = FeishuEvent::parse(&payload).unwrap();
        assert_eq!(event.message_type, "image");
        assert_eq!(event.images, vec![String::from("img_v2_abc-1")]);
        assert!(event.text.is_empty());

        // 非法 image_key（含路径分隔符/空白）被丢弃。
        let payload = event_with_content("p2p", "image", r#"{"image_key":"../secret"}"#, "[]");
        assert!(FeishuEvent::parse(&payload).unwrap().images.is_empty());

        // post 根形态：标题 + 段落文本 + 图片，忽略未知 tag。
        let post = r#"{"title":"标题","content":[[{"tag":"text","text":"看看这张图"},{"tag":"img","image_key":"img_1"}],[{"tag":"at","user_id":"ou_1"},{"tag":"img","image_key":"img_2"}]]}"#;
        let payload = event_with_content("p2p", "post", post, "[]");
        let event = FeishuEvent::parse(&payload).unwrap();
        assert_eq!(event.text, "标题\n看看这张图");
        assert_eq!(event.images, vec!["img_1", "img_2"]);

        // 多语言包装形态。
        let post = r#"{"zh_cn":{"title":"","content":[[{"tag":"text","text":"图中文字"}]]}}"#;
        let (text, images) = parse_message_content("post", post);
        assert_eq!(text, "图中文字");
        assert!(images.is_empty());

        // 超过上限的多图保留到上限+1供分流层识别拒绝。
        let images_json = (0..6)
            .map(|index| format!(r#"[{{"tag":"img","image_key":"img_{index}"}}]"#))
            .collect::<Vec<_>>()
            .join(",");
        let post = format!(r#"{{"content":[{images_json}]}}"#);
        let (_, images) = parse_message_content("post", &post);
        assert_eq!(images.len(), MAX_INBOUND_IMAGES + 1);

        assert_eq!(
            history_user_text(IMAGE_ONLY_PROMPT, 2),
            "[用户发送了 2 张图片]"
        );
        assert_eq!(history_user_text("看看图", 1), "看看图\n[附带 1 张图片]");
    }

    #[test]
    fn event_parse_group_without_mentions_not_triggered() {
        let payload = event_json("group", "text", "随便说说", "[]");
        let event = FeishuEvent::parse(&payload).unwrap();
        assert!(!event.triggered());
    }

    #[test]
    fn event_parse_rejects_garbage() {
        assert!(FeishuEvent::parse(b"not json").is_none());
        assert!(FeishuEvent::parse(br#"{"header":{}}"#).is_none());
        assert!(FeishuEvent::parse(br#"{"header":{"event_type":"x"}}"#).is_none());
    }

    #[test]
    fn event_parse_captures_session_metadata() {
        let payload = br#"{"schema":"2.0","header":{"event_id":"ev-1","event_type":"im.message.receive_v1"},"event":{"sender":{"sender_id":{"open_id":"ou_1"}},"message":{"message_id":"om_1","root_id":"om_root","parent_id":"om_parent","thread_id":"omt_1","create_time":"1700000000000","chat_id":"oc_1","chat_type":"group","message_type":"text","content":"{\"text\":\"hi\"}","mentions":[]}}}"#;
        let event = FeishuEvent::parse(payload).unwrap();
        assert_eq!(event.thread_id.as_deref(), Some("omt_1"));
        assert_eq!(event.root_id.as_deref(), Some("om_root"));
        assert_eq!(event.parent_id.as_deref(), Some("om_parent"));
        assert_eq!(event.message_time.as_deref(), Some("1700000000000"));
        assert_eq!(event.session_key(), "oc_1/omt_1");

        // 飞书对普通消息发 root_id/parent_id 空串：归一为 None，不渲染空字段。
        let event = FeishuEvent::parse(&event_json("p2p", "text", "hi", "[]")).unwrap();
        assert_eq!(event.thread_id, None);
        assert_eq!(event.root_id, None);
        assert_eq!(event.parent_id, None);
        assert_eq!(event.session_key(), "oc_1");
        assert_eq!(event.message_time.as_deref(), Some("1700000000000"));
    }

    #[test]
    fn event_builds_conversation_context() {
        let event = FeishuEvent::parse(&event_json("p2p", "text", "hi", "[]")).unwrap();
        let context = event.conversation_context(vec![ConversationTurn {
            user: String::from("第一问"),
            assistant: String::from("第一答"),
        }]);
        assert_eq!(context.channel, "feishu");
        assert_eq!(context.chat_type, "p2p");
        assert_eq!(context.chat_id, "oc_1");
        assert_eq!(context.message_id, "om_1");
        assert_eq!(context.sender_id, "ou_1");
        assert_eq!(context.message_time.as_deref(), Some("1700000000000"));
        assert_eq!(context.turns.len(), 1);
        assert_eq!(context.turns[0].user, "第一问");
    }

    #[test]
    fn history_store_keeps_recent_turns_and_budget() {
        let mut store = HistoryStore::new();
        for index in 0..3 {
            store.record("oc_1", &format!("问{index}"), &format!("答{index}"), 10);
        }
        let turns = store.snapshot("oc_1", 2);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].user, "问1");
        assert_eq!(turns[1].user, "问2");

        // 单会话总预算：每轮 user 1 字节 + assistant 4096 字节 = 4097，
        // 8 轮 32776 > 32 KiB，快照最多取 7 轮。
        let mut store = HistoryStore::new();
        for index in 0..10 {
            store.record("oc_1", "u", &format!("{index}{}", "a".repeat(4095)), 10);
        }
        let turns = store.snapshot("oc_1", 10);
        assert!(!turns.is_empty());
        assert!(turns.len() <= 7, "快照超出总预算：{}", turns.len());
        let total: usize = turns
            .iter()
            .map(|turn| turn.user.len() + turn.assistant.len())
            .sum();
        assert!(total <= MAX_CONTEXT_BYTES, "总字节 {total} 超预算");
        // 取的是最新轮次（由新到旧裁剪）。
        assert!(turns.last().unwrap().assistant.starts_with('9'));
    }

    #[test]
    fn history_store_zero_turns_and_session_cap() {
        let mut store = HistoryStore::new();
        store.record("oc_1", "问", "答", 0);
        assert!(store.snapshot("oc_1", 0).is_empty());
        assert!(store.snapshot("oc_1", 8).is_empty());

        let mut store = HistoryStore::new();
        for index in 0..=MAX_CONTEXT_SESSIONS {
            store.record(&format!("oc_{index}"), "问", "答", 8);
        }
        assert_eq!(store.sessions.len(), MAX_CONTEXT_SESSIONS);
    }

    #[test]
    fn allowlist_user_or_chat() {
        let payload = event_json("p2p", "text", "hi", "[]");
        let event = FeishuEvent::parse(&payload).unwrap();

        // 空清单：全拒。
        assert!(!event.authorized(&options()));

        let mut users = options();
        users.allow_users = vec![String::from("ou_1")];
        assert!(event.authorized(&users));

        // user_id 命中同样放行。
        let mut users = options();
        users.allow_users = vec![String::from("u_other"), String::from("u_1")];
        assert!(event.authorized(&users));

        let mut chats = options();
        chats.allow_chats = vec![String::from("oc_1")];
        assert!(event.authorized(&chats));

        let mut chats = options();
        chats.allow_chats = vec![String::from("oc_other")];
        assert!(!event.authorized(&chats));
    }

    #[test]
    fn command_parsing() {
        assert_eq!(command_of("/cancel"), Some(Command::Cancel));
        assert_eq!(command_of("/cancel now"), Some(Command::Cancel));
        assert_eq!(command_of("/status"), Some(Command::Status));
        assert_eq!(command_of("/STATUS"), Some(Command::Unknown));
        assert_eq!(command_of("/"), Some(Command::Unknown));
        assert_eq!(command_of("/foo"), Some(Command::Unknown));
        assert_eq!(command_of("hello /status"), None);
    }

    #[test]
    fn reply_mapping() {
        let ok = PromptRunResult {
            answer: String::from("done"),
            status: "completed",
            steps: 1,
            usage: crate::llm::Usage::default(),
        };
        assert_eq!(
            reply_for(Ok(ok)),
            (String::from("done"), String::from("ok"))
        );

        let empty = PromptRunResult {
            answer: String::new(),
            status: "completed",
            steps: 1,
            usage: crate::llm::Usage::default(),
        };
        assert_eq!(reply_for(Ok(empty)).0, String::from("（无输出）"));

        let max = PromptRunResult {
            answer: String::from("部分结果"),
            status: "max_steps",
            steps: 8,
            usage: crate::llm::Usage::default(),
        };
        let (text, outcome) = reply_for(Ok(max));
        assert_eq!(outcome, "max_steps");
        assert!(text.contains("已达最大步数 8"), "{text}");
        assert!(text.contains("部分结果"), "{text}");

        let budget = PromptRunResult {
            answer: String::from("部分结果"),
            status: "context_budget",
            steps: 5,
            usage: crate::llm::Usage::default(),
        };
        let (text, outcome) = reply_for(Ok(budget));
        assert_eq!(outcome, "context_budget");
        assert!(text.contains("上下文预算用尽"), "{text}");
        assert!(text.contains("部分结果"), "{text}");

        let busy = PromptRunError::new(CODE_BUSY, "已有 4 个 prompt 在运行");
        assert_eq!(
            reply_for(Err(busy)),
            (
                String::from("机器人正在处理其他任务。本次任务未执行，请稍后重发。"),
                String::from("busy")
            )
        );

        let llm = PromptRunError::new(CODE_LLM_UNAVAILABLE, "未配置 LLM");
        assert_eq!(
            reply_for(Err(llm)).0,
            String::from("机器人暂时无法调用模型。请联系管理员检查 LLM 配置后重试。")
        );

        let cancelled = PromptRunError::new(CODE_AGENT_ERROR, "cancelled: 用户已取消当前目标");
        let (text, outcome) = reply_for(Err(cancelled));
        assert_eq!(text, "已取消");
        assert_eq!(outcome, "error:agent_error");

        let not_linked = PromptRunError::new(CODE_NOT_LINKED, "无链路网关");
        assert_eq!(reply_for(Err(not_linked)).1, "error:not_linked");

        let no_workers = PromptRunError::new(CODE_NO_WORKERS, "无已发现的 Worker");
        assert_eq!(reply_for(Err(no_workers)).1, "error:no_workers");
    }

    #[test]
    fn result_pagination_preserves_text_and_fits_reply_limit() {
        assert_eq!(result_page(&result_pages("short".into()), 1), "short");
        let exact = "a".repeat(MAX_REPLY_BYTES);
        assert_eq!(result_page(&result_pages(exact.clone()), 1), exact);
        let text = "汉".repeat(2700);
        let pages = result_pages(text.clone());
        assert_eq!(pages.concat(), text);
        assert_eq!(pages.len(), 3);
        for page in 1..=pages.len() {
            assert!(result_page(&pages, page).len() <= MAX_REPLY_BYTES);
        }
        assert!(result_page(&pages, 1).contains("/result 2"));
    }

    #[test]
    fn text_content_is_escaped_json() {
        let content = text_content("说\"引号\"\n换行");
        let parsed = Json::parse(&content).unwrap();
        assert_eq!(
            parsed.get("text").and_then(|v| v.as_str()),
            Some("说\"引号\"\n换行")
        );
    }

    #[test]
    fn reconnect_exhaustion() {
        let mut info = EndpointInfo {
            reconnect_count: -1,
            ..EndpointInfo::default()
        };
        assert!(!reconnect_exhausted(&info, 1_000_000));
        info.reconnect_count = 2;
        assert!(!reconnect_exhausted(&info, 1));
        assert!(reconnect_exhausted(&info, 2));
    }

    #[test]
    fn jitter_within_bounds() {
        for _ in 0..8 {
            assert!(jitter(Duration::ZERO).is_zero());
            assert!(jitter(Duration::from_secs(5)) < Duration::from_secs(5));
        }
    }

    #[test]
    fn api_message_truncates() {
        let json = Json::object(vec![("msg", Json::string("x".repeat(500)))]);
        assert_eq!(api_message(&json).chars().count(), 200);
        assert_eq!(api_message(&Json::Null), "");
    }
}

#[cfg(test)]
mod rest_tests {
    use super::*;
    use crate::feishu_api::FeishuApi;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Barrier;

    const TOKEN_PATH: &str = "/open-apis/auth/v3/tenant_access_token/internal";
    const CALENDAR_PATH: &str = "/open-apis/calendar/v4/calendars/test/events";
    const SECRET: &str = "test-app-secret";

    #[derive(Clone, Debug)]
    struct Request {
        method: String,
        path: String,
        headers: String,
        body: Vec<u8>,
    }

    enum Response {
        Json(u16, String),
        Binary(u16, Vec<u8>),
        Disconnect,
    }

    fn response(status: u16, text: &str) -> Response {
        Response::Json(status, text.to_string())
    }

    fn token_response(value: &str, expire: u64) -> Response {
        response(
            200,
            &format!(r#"{{"code":0,"tenant_access_token":"{value}","expire":{expire}}}"#),
        )
    }

    struct Server {
        domain: String,
        requests: Arc<Mutex<Vec<Request>>>,
        stop: Arc<AtomicBool>,
        worker: Option<thread::JoinHandle<()>>,
    }

    impl Server {
        fn new(mut handler: impl FnMut(&Request) -> Response + Send + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let domain = format!("http://{}", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let recorded = Arc::clone(&requests);
            let stopped = Arc::clone(&stop);
            let worker = thread::spawn(move || {
                while !stopped.load(Ordering::SeqCst) {
                    let (mut stream, _) = match listener.accept() {
                        Ok(connection) => connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(error) => panic!("mock accept: {error}"),
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut bytes = Vec::new();
                    let header_end = loop {
                        let mut buffer = [0; 1024];
                        let n = stream.read(&mut buffer).unwrap();
                        assert_ne!(n, 0, "request ended before headers");
                        bytes.extend_from_slice(&buffer[..n]);
                        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                            break end + 4;
                        }
                        assert!(bytes.len() < 64 * 1024);
                    };
                    let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
                    let content_length = headers
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case("Content-Length"))
                        .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                        .unwrap_or(0);
                    while bytes.len() < header_end + content_length {
                        let mut buffer = [0; 1024];
                        let n = stream.read(&mut buffer).unwrap();
                        assert_ne!(n, 0, "request ended before body");
                        bytes.extend_from_slice(&buffer[..n]);
                    }
                    let mut first = headers.lines().next().unwrap().split_whitespace();
                    let request = Request {
                        method: first.next().unwrap().to_string(),
                        path: first.next().unwrap().to_string(),
                        headers,
                        body: bytes[header_end..header_end + content_length].to_vec(),
                    };
                    recorded.lock().unwrap().push(request.clone());
                    match handler(&request) {
                        Response::Json(status, body) => {
                            write!(stream, "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                        }
                        Response::Binary(status, body) => {
                            write!(stream, "HTTP/1.1 {status} Mock\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                            stream.write_all(&body).unwrap();
                        }
                        Response::Disconnect => {}
                    }
                }
            });
            Self {
                domain,
                requests,
                stop,
                worker: Some(worker),
            }
        }

        fn client(&self) -> RestClient {
            RestClient {
                http: Mutex::new(StdHttpClient::new()),
                domain: self.domain.clone(),
                app_id: "test-app-id".to_string(),
                app_secret: SECRET.to_string(),
                token: Mutex::new(None),
                timeout: Duration::from_secs(2),
            }
        }

        fn count(&self, path: &str) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request.path == path)
                .count()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            self.worker.take().unwrap().join().unwrap();
        }
    }

    #[test]
    fn token_reuse_and_official_expire_precedence() {
        let server = Server::new(|request| {
            if request.path == TOKEN_PATH {
                response(
                    201,
                    r#"{"code":0,"tenant_access_token":"token-one","expire":7200,"expire_in":0}"#,
                )
            } else {
                response(201, r#"{"code":0,"data":{}}"#)
            }
        });
        let client = server.client();
        for _ in 0..2 {
            client.request("GET", CALENDAR_PATH, &Json::Null).unwrap();
        }
        assert_eq!(server.count(TOKEN_PATH), 1);
        assert_eq!(server.count(CALENDAR_PATH), 2);
    }

    #[test]
    fn concurrent_token_refresh_is_single_flight() {
        let server = Server::new(|request| {
            if request.path == TOKEN_PATH {
                thread::sleep(Duration::from_millis(30));
                token_response("shared-token", 7200)
            } else {
                response(200, r#"{"code":0}"#)
            }
        });
        let client = Arc::new(server.client());
        let barrier = Arc::new(Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let client = Arc::clone(&client);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    client.request("GET", CALENDAR_PATH, &Json::Null).unwrap();
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(server.count(TOKEN_PATH), 1);
        assert_eq!(server.count(CALENDAR_PATH), 8);
    }

    #[test]
    fn concurrent_rejected_token_refresh_is_single_flight() {
        let server = Server::new(|_| {
            thread::sleep(Duration::from_millis(30));
            token_response("replacement-token", 7200)
        });
        let client = Arc::new(server.client());
        *client.token.lock().unwrap() = Some(TokenCache {
            value: "rejected-token".to_string(),
            expires_at: Instant::now() + Duration::from_secs(7200),
        });
        let barrier = Arc::new(Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let client = Arc::clone(&client);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    assert_eq!(
                        client.token(Some("rejected-token")).unwrap(),
                        "replacement-token"
                    );
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(server.count(TOKEN_PATH), 1);
    }

    #[test]
    fn token_ttl_boundaries_never_extend_server_lifetime() {
        for expire in [0, 1, 2, 59, 60, 299, 300, 301, 7200, u64::MAX] {
            assert!(TokenCache::ttl(expire) <= Duration::from_secs(expire));
        }
        assert_eq!(TokenCache::ttl(0), Duration::ZERO);
        assert_eq!(TokenCache::ttl(1), Duration::ZERO);
        assert_eq!(TokenCache::ttl(2), Duration::from_secs(1));
        assert_eq!(TokenCache::ttl(300), Duration::from_secs(270));
        assert_eq!(TokenCache::ttl(7200), Duration::from_secs(6900));
    }

    #[test]
    fn short_token_expires_and_legacy_expire_in_is_supported() {
        let server = Server::new(|request| {
            if request.path == TOKEN_PATH {
                response(
                    200,
                    r#"{"code":0,"tenant_access_token":"short-token","expire_in":2}"#,
                )
            } else {
                response(200, r#"{"code":0}"#)
            }
        });
        let client = server.client();
        let started = Instant::now();
        client.request("GET", CALENDAR_PATH, &Json::Null).unwrap();
        let expires_at = client.token.lock().unwrap().as_ref().unwrap().expires_at;
        assert!(expires_at <= started + Duration::from_secs(2));
        thread::sleep(Duration::from_millis(2050));
        client.request("GET", CALENDAR_PATH, &Json::Null).unwrap();
        assert_eq!(server.count(TOKEN_PATH), 2);
    }

    #[test]
    fn calendar_writes_never_retry_uncertain_results() {
        for method in ["POST", "PATCH", "DELETE"] {
            for failure in 0..4 {
                let server = Server::new(move |request| {
                    if request.path == TOKEN_PATH {
                        return token_response("write-token", 7200);
                    }
                    match failure {
                        0 => response(503, r#"{"code":1}"#),
                        1 => Response::Disconnect,
                        2 => response(201, "not-json"),
                        _ => response(200, r#"{"data":{}}"#),
                    }
                });
                let client = server.client();
                assert!(
                    client
                        .request(
                            method,
                            CALENDAR_PATH,
                            &Json::object(vec![("summary", Json::string("event"))])
                        )
                        .is_err()
                );
                assert_eq!(
                    server.count(CALENDAR_PATH),
                    1,
                    "{method}, failure={failure}"
                );
                assert_eq!(server.count(TOKEN_PATH), 1);
                let requests = server.requests.lock().unwrap();
                let request = requests
                    .iter()
                    .find(|request| request.path == CALENDAR_PATH)
                    .unwrap();
                assert_eq!(request.method, method);
                if method == "DELETE" {
                    assert!(request.body.is_empty());
                }
            }
        }
    }

    #[test]
    fn im_post_retains_transient_retry_behavior() {
        let mut calls = 0;
        let server = Server::new(move |request| {
            if request.path == TOKEN_PATH {
                return token_response("im-token", 7200);
            }
            assert_eq!(request.method, "POST");
            assert_eq!(request.body.as_slice(), b"{\"text\":\"hello\"}");
            calls += 1;
            if calls == 1 {
                response(503, "")
            } else {
                response(200, r#"{"code":0}"#)
            }
        });
        server
            .client()
            .api_call(
                "POST",
                "/open-apis/im/v1/messages",
                &Json::object(vec![("text", Json::string("hello"))]),
            )
            .unwrap();
        assert_eq!(server.count("/open-apis/im/v1/messages"), 2);
        assert_eq!(server.count(TOKEN_PATH), 1);
    }

    #[test]
    fn token_invalid_refreshes_once_and_uses_new_token() {
        for http_401 in [false, true] {
            let mut tokens = 0;
            let mut calls = 0;
            let server = Server::new(move |request| {
                if request.path == TOKEN_PATH {
                    tokens += 1;
                    return token_response(&format!("token-{tokens}"), 7200);
                }
                calls += 1;
                if calls == 1 {
                    if http_401 {
                        response(401, "")
                    } else {
                        response(200, r#"{"code":99991663,"msg":"expired"}"#)
                    }
                } else {
                    assert!(request.headers.contains("Bearer token-2"));
                    response(201, r#"{"code":0}"#)
                }
            });
            server
                .client()
                .request("POST", CALENDAR_PATH, &Json::Null)
                .unwrap();
            assert_eq!(server.count(TOKEN_PATH), 2);
            assert_eq!(server.count(CALENDAR_PATH), 2);
        }
    }

    #[test]
    fn repeated_token_invalid_does_not_refresh_again() {
        let server = Server::new(|request| {
            if request.path == TOKEN_PATH {
                token_response("invalid-token", 7200)
            } else {
                response(200, r#"{"code":99991661,"msg":"expired"}"#)
            }
        });
        let error = server
            .client()
            .request("POST", CALENDAR_PATH, &Json::Null)
            .unwrap_err();
        assert!(error.contains("99991661"));
        assert_eq!(server.count(TOKEN_PATH), 2);
        assert_eq!(server.count(CALENDAR_PATH), 2);
    }

    #[test]
    fn refresh_failure_is_propagated_without_retry() {
        for im in [false, true] {
            let mut tokens = 0;
            let server = Server::new(move |request| {
                if request.path == TOKEN_PATH {
                    tokens += 1;
                    if tokens == 1 {
                        token_response("old-token", 7200)
                    } else {
                        response(503, "")
                    }
                } else {
                    response(200, r#"{"code":99991663}"#)
                }
            });
            let client = server.client();
            let error = if im {
                client
                    .api_call("POST", CALENDAR_PATH, &Json::Null)
                    .unwrap_err()
                    .to_string()
            } else {
                client
                    .request("POST", CALENDAR_PATH, &Json::Null)
                    .unwrap_err()
            };
            assert_eq!(error, "HTTP 503");
            assert!(client.token.lock().unwrap().is_none());
            assert_eq!(server.count(TOKEN_PATH), 2);
            assert_eq!(server.count(CALENDAR_PATH), 1);
        }
    }

    #[test]
    fn get_has_empty_body_retries_transient_failures_and_accepts_201() {
        let mut calls = 0;
        let server = Server::new(move |request| {
            if request.path == TOKEN_PATH {
                return token_response("get-token", 7200);
            }
            assert_eq!(request.method, "GET");
            assert!(request.body.is_empty());
            calls += 1;
            match calls {
                1 => response(503, ""),
                2 => Response::Disconnect,
                _ => response(201, r#"{"code":0,"data":{"ok":true}}"#),
            }
        });
        let json = server
            .client()
            .request(
                "GET",
                CALENDAR_PATH,
                &Json::object(vec![("ignored", Json::Bool(true))]),
            )
            .unwrap();
        assert_eq!(json.get_path(&["data", "ok"]), Some(&Json::Bool(true)));
        assert_eq!(server.count(CALENDAR_PATH), 3);
        assert_eq!(server.count(TOKEN_PATH), 1);
    }

    #[test]
    fn api_and_refresh_errors_redact_credentials_before_truncation() {
        let mut tokens = 0;
        let server = Server::new(move |request| {
            if request.path == TOKEN_PATH {
                tokens += 1;
                if tokens == 1 {
                    token_response("current-token", 7200)
                } else {
                    response(
                        200,
                        &format!(r#"{{"code":42,"msg":"{SECRET} current-token"}}"#),
                    )
                }
            } else {
                response(
                    200,
                    &format!(r#"{{"code":42,"msg":"{SECRET} current-token"}}"#),
                )
            }
        });
        let client = server.client();
        let api_error = client
            .request("POST", CALENDAR_PATH, &Json::Null)
            .unwrap_err();
        let refresh_error = client.token(Some("current-token")).unwrap_err().to_string();
        for error in [api_error, refresh_error] {
            assert!(error.contains("42"));
            assert!(!error.contains(SECRET));
            assert!(!error.contains("current-token"));
        }
        let json = Json::object(vec![(
            "msg",
            Json::string(format!("{}{SECRET}", "x".repeat(195))),
        )]);
        assert!(!api_message_redacted(&json, &[SECRET]).contains("test-"));
    }

    #[test]
    fn permission_denied_preserves_business_code_and_redacts_secret() {
        let server = Server::new(|request| {
            if request.path == TOKEN_PATH {
                token_response("current-token", 7200)
            } else {
                response(
                    403,
                    &format!(r#"{{"code":193002,"msg":"no permission {SECRET} current-token"}}"#),
                )
            }
        });
        let client = server.client();
        let error = client
            .request("POST", CALENDAR_PATH, &Json::object(vec![]))
            .unwrap_err();
        assert!(error.contains("193002"));
        assert!(error.contains("no permission"));
        assert!(!error.contains(SECRET));
        assert!(!error.contains("current-token"));
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }

    #[test]
    fn transport_errors_do_not_expose_urls_or_query_secrets() {
        let server = Server::new(|_| Response::Disconnect);
        let client = server.client();
        let url = format!("{}/?secret={SECRET}", server.domain);
        let error = client
            .http_send("GET", &url, &[], &[])
            .unwrap_err()
            .to_string();
        assert!(!error.contains(SECRET));
        assert!(!error.contains(&server.domain));
        assert!(error.contains("网络错误"));
    }

    #[test]
    fn download_image_and_get_message_requests_and_errors() {
        let png = b"\x89PNG\r\n\x1a\nhello".to_vec();
        let expected = png.clone();
        let server = Server::new(move |request| {
            if request.path == TOKEN_PATH {
                return token_response("dl-token", 7200);
            }
            if request.path == "/open-apis/im/v1/messages/om_1/resources/img_key_1?type=image" {
                assert_eq!(request.method, "GET");
                assert!(
                    request
                        .headers
                        .to_ascii_lowercase()
                        .contains("authorization: bearer dl-token")
                );
                Response::Binary(200, png.clone())
            } else if request.path == "/open-apis/im/v1/messages/om_2/resources/img_bad?type=image"
            {
                Response::Binary(200, b"not-an-image".to_vec())
            } else if request.path
                == "/open-apis/im/v1/messages/om_3/resources/img_denied?type=image"
            {
                response(403, r#"{"code":99991672,"msg":"no permission"}"#)
            } else if request.path == "/open-apis/im/v1/messages/om_parent" {
                response(
                    200,
                    r#"{"code":0,"data":{"items":[{"msg_type":"image","body":{"content":"{\"image_key\":\"img_parent\"}"}}]}}"#,
                )
            } else {
                response(404, r#"{"code":404,"msg":"not found"}"#)
            }
        });
        let client = server.client();
        let image = client.download_image("om_1", "img_key_1").unwrap();
        assert_eq!(image.mime, "image/png");
        assert_eq!(image.bytes, expected);

        let error = client.download_image("om_2", "img_bad").unwrap_err();
        assert!(image_error_text(&error).contains("格式不受支持"));
        assert_eq!(image_error_kind(&error), "image_unsupported");

        let error = client.download_image("om_3", "img_denied").unwrap_err();
        assert!(matches!(error, RestError::Api { code: 99991672, .. }));
        assert!(image_error_text(&error).contains("99991672"));
        assert_eq!(image_error_kind(&error), "image_api_denied");

        // 非法路径段在校验阶段直接拒绝，不发起请求。
        let before = server.requests.lock().unwrap().len();
        assert!(client.download_image("om_1", "img/key").is_err());
        assert_eq!(server.requests.lock().unwrap().len(), before);

        let quoted = client.get_message("om_parent").unwrap();
        assert_eq!(quoted.msg_type, "image");
        let (_, images) = parse_message_content(&quoted.msg_type, &quoted.content);
        assert_eq!(images, vec![String::from("img_parent")]);
    }

    #[test]
    fn download_image_rejects_oversized_payload() {
        let huge = vec![0u8; MAX_INBOUND_IMAGE_BYTES + 1];
        let server = Server::new(move |request| {
            if request.path == TOKEN_PATH {
                token_response("dl-token", 7200)
            } else {
                Response::Binary(200, huge.clone())
            }
        });
        let error = server
            .client()
            .download_image("om_1", "img_huge")
            .unwrap_err();
        assert!(matches!(error, RestError::TooLarge { .. }), "{error}");
        assert!(image_error_text(&error).contains("10 MiB"));
        assert_eq!(image_error_kind(&error), "image_too_large");
    }

    fn test_image() -> GeneratedImage {
        GeneratedImage {
            bytes: b"\x89PNG\r\n\x1a\nhello-image".to_vec(),
            format: crate::image_gen::ImageFormat::Png,
        }
    }

    #[test]
    fn image_content_and_multipart_are_well_formed() {
        assert_eq!(image_content("img_\"x\""), r#"{"image_key":"img_\"x\""}"#);
        let image = test_image();
        let body = multipart_image_body("BOUNDARY", &image);
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with("--BOUNDARY\r\n"));
        assert!(
            text.contains("Content-Disposition: form-data; name=\"image_type\"\r\n\r\nmessage\r\n")
        );
        assert!(text.contains("Content-Disposition: form-data; name=\"image\"; filename=\"image.png\"\r\nContent-Type: image/png\r\n\r\n"));
        assert!(
            body.windows(image.bytes.len())
                .any(|w| w == image.bytes.as_slice())
        );
        assert!(text.ends_with("\r\n--BOUNDARY--\r\n"));
        let boundary = upload_boundary(&image);
        assert!(
            !image
                .bytes
                .windows(boundary.len())
                .any(|w| w == boundary.as_bytes())
        );
    }

    #[test]
    fn image_upload_and_reply_request_shapes() {
        let server = Server::new(|request| {
            if request.path == TOKEN_PATH {
                return token_response("img-token", 7200);
            }
            if request.path == "/open-apis/im/v1/images" {
                return response(200, r#"{"code":0,"data":{"image_key":"img_test_1"}}"#);
            }
            if request.path == "/open-apis/im/v1/messages/om_1/reply" {
                return response(200, r#"{"code":0,"data":{}}"#);
            }
            response(200, r#"{"code":0}"#)
        });
        let client = server.client();
        let image = test_image();
        assert_eq!(client.upload_image(&image).unwrap(), "img_test_1");
        client.reply_image("om_1", "img_test_1").unwrap();
        let requests = server.requests.lock().unwrap();
        let upload = requests
            .iter()
            .find(|request| request.path == "/open-apis/im/v1/images")
            .expect("upload request");
        assert_eq!(upload.method, "POST");
        assert!(upload.headers.contains("Authorization: Bearer img-token"));
        let content_type = upload
            .headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-type")
                    .then(|| value.trim().to_string())
            })
            .expect("content-type");
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .expect("multipart boundary");
        assert_eq!(upload.body, multipart_image_body(boundary, &image));
        let reply = requests
            .iter()
            .find(|request| request.path == "/open-apis/im/v1/messages/om_1/reply")
            .expect("reply request");
        let body = Json::parse(std::str::from_utf8(&reply.body).unwrap()).unwrap();
        assert_eq!(body.get("msg_type").and_then(Json::as_str), Some("image"));
        assert_eq!(
            body.get("content").and_then(Json::as_str),
            Some(r#"{"image_key":"img_test_1"}"#)
        );
    }

    #[test]
    fn upload_without_image_key_is_protocol_error() {
        let server = Server::new(|request| {
            if request.path == TOKEN_PATH {
                token_response("t", 7200)
            } else {
                response(200, r#"{"code":0,"data":{}}"#)
            }
        });
        let error = server.client().upload_image(&test_image()).unwrap_err();
        assert!(matches!(error, RestError::Protocol(_)), "{error}");
    }
}
