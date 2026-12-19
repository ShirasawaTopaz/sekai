//! 配置：环境变量默认值 + CLI 参数覆盖。
//!
//! 安全约束：
//! - API key、MQTT 密码只从环境变量读取，或由 CLI 显式传入；Debug 输出脱敏；
//! - 不读取、不写回任何凭据文件；
//! - trace 路径只决定写到哪里，本身不包含凭据。
//!
//! 环境变量以计划为准，并兼容常见的简写：
//!
//! | 变量 | 简写 | 含义 |
//! | --- | --- | --- |
//! | SEKAI_LLM_API | - | 接口形态：deepseek（默认）/openai/openai-responses/anthropic |
//! | SEKAI_LLM_API_KEY | - | 通用 LLM API key（也接受各提供方专用变量与历史 API_KEY） |
//! | SEKAI_LLM_BASE_URL | - | 通用 LLM base URL（也接受各提供方专用变量与历史 BASE_URL） |
//! | SEKAI_ROUTER_MODEL / SEKAI_LLM_MODEL | - | 模型名（缺省按接口取默认） |
//! | DEEPSEEK_API_KEY | API_KEY | DeepSeek API key（兼容旧配置） |
//! | DEEPSEEK_BASE_URL | BASE_URL | DeepSeek base URL（兼容旧配置） |
//! | OPENAI_API_KEY / ANTHROPIC_API_KEY | - | OpenAI / Anthropic API key |
//! | OPENAI_BASE_URL / ANTHROPIC_BASE_URL | - | OpenAI / Anthropic base URL |
//! | SEKAI_MQTT_ADDR | - | broker host:port |
//! | SEKAI_MQTT_USERNAME / PASSWORD | - | MQTT 凭据 |
//! | SEKAI_TOPIC_ROOT | - | 主题根 |
//! | SEKAI_ROUTER_TRACE | - | JSONL trace 路径 |
//! | SEKAI_PROMPT_ADDR | - | prompt ingress 监听地址（HOST:PORT 或 off） |
//! | SEKAI_FEISHU_* | - | 飞书入口配置（`--feishu`；见 docs/sekai-feishu.md §8） |
//! | SEKAI_IMAGE_* | - | 飞书绘图工具（OpenAI 兼容 Images API；见 docs/sekai-feishu.md §8） |
//! | SEKAI_MAX_STEPS / SEKAI_DDL_MS / SEKAI_TIMEOUT_MS / SEKAI_WAIT_WORKER_MS / SEKAI_HTTP_TIMEOUT_MS | - | 调参（MAX_STEPS 缺省：直连 PC Worker 不设上限、MQTT 为 12） |
//! | SEKAI_CONTEXT_RETAIN_STEPS / SEKAI_CONTEXT_BUDGET_BYTES | - | 上下文治理：保留工具结果轮数 / 估算字节预算 |

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;

use sekai::sekai_device_list::Endpoint;
use sekai::sekai_wire::{MAX_DDL_MS, validate_worker_id};

use crate::tools::normalize_task_names;

use crate::agent::{ContextPolicy, DEFAULT_CONTEXT_BUDGET_BYTES, DEFAULT_CONTEXT_RETAIN_STEPS};
use crate::llm::LlmApi;
use crate::topic::{DEFAULT_TOPIC_ROOT, TopicError, TopicRoot};

/// 默认接口形态（DeepSeek：保持既有默认行为与 DeepSeek 优化）。
pub const DEFAULT_API: LlmApi = LlmApi::DeepSeek;
/// 默认模型（DeepSeek）。
pub const DEFAULT_MODEL: &str = "deepseek-flash";
/// 默认 base URL（DeepSeek）。
pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
/// 环境变量名：LLM 接口形态（deepseek/openai/openai-responses/anthropic）。
pub const ENV_LLM_API: &str = "SEKAI_LLM_API";
/// 环境变量名：通用 LLM API key。
pub const ENV_LLM_API_KEY: &str = "SEKAI_LLM_API_KEY";
/// 环境变量名：通用 LLM base URL。
pub const ENV_LLM_BASE_URL: &str = "SEKAI_LLM_BASE_URL";
/// 环境变量名：模型别名。
pub const ENV_LLM_MODEL: &str = "SEKAI_LLM_MODEL";
/// 环境变量名：OpenAI API key。
pub const ENV_OPENAI_API_KEY: &str = "OPENAI_API_KEY";
/// 环境变量名：OpenAI base URL。
pub const ENV_OPENAI_BASE_URL: &str = "OPENAI_BASE_URL";
/// 环境变量名：Anthropic API key。
pub const ENV_ANTHROPIC_API_KEY: &str = "ANTHROPIC_API_KEY";
/// 环境变量名：Anthropic base URL。
pub const ENV_ANTHROPIC_BASE_URL: &str = "ANTHROPIC_BASE_URL";
/// 默认最大 agent 步数：**非 PC Worker 链路（MQTT/嵌入式）**的默认上限。
///
/// 直连 PC Worker（stdio/tcp）默认不设上限（见 [`Config::max_steps`]）；
/// 显式 `--max-steps` / `SEKAI_MAX_STEPS` 对两类链路都生效。
pub const DEFAULT_MAX_STEPS: u32 = 12;

/// 未显式给出步数上限时按链路的默认值。
///
/// 直连链路 = PC Worker（同机 `crate/sekai-worker`），不设上限；MQTT 链路 =
/// 嵌入式 Worker，保留 [`DEFAULT_MAX_STEPS`]。显式 `--max-steps`/
/// `SEKAI_MAX_STEPS`/请求级 `max_steps` 优先，不受本函数影响。
///
/// 运行期改写链路（REPL `/link`、serve `link` 请求）的前端在未显式指定步数
/// 上限时用本函数重新取值（见 `Session::sync_hub`、`ServeState::sync_prompt_hub`）。
pub const fn default_max_steps_for(link: LinkMode) -> Option<u32> {
    if link.is_direct() {
        None
    } else {
        Some(DEFAULT_MAX_STEPS)
    }
}
/// 默认 DDL（毫秒）。
///
/// 与 `pc.exec` 自身的 10s 上限对齐（B4.1）：默认 10s + 控制端 5s 余量，
/// 避免多数真实命令被 Router 先判超时；长任务（pc.ask 等）由调用方显式
/// 传更大的 `ddl_ms`（上限见 `MAX_DDL_MS`）。
pub const DEFAULT_DDL_MS: u32 = 10_000;
/// 默认等待Worker上线时间（毫秒）。
pub const DEFAULT_WAIT_WORKER_MS: u64 = 5_000;
/// 默认 HTTP 超时（毫秒）。
pub const DEFAULT_HTTP_TIMEOUT_MS: u64 = 90_000;
/// 默认直连监听地址（tcp 链路；与 sekai-worker 文档示例端口一致）。
pub const DEFAULT_LISTEN_ADDR: &str = "127.0.0.1:7421";
/// 默认 Worker 子进程程序（stdio 链路）。
pub const DEFAULT_WORKER_BIN: &str = "sekai-worker";

/// 环境变量名：API key。
pub const ENV_API_KEY: &str = "DEEPSEEK_API_KEY";
/// 环境变量名：API key 简写。
pub const ENV_API_KEY_ALT: &str = "API_KEY";
/// 环境变量名：base URL。
pub const ENV_BASE_URL: &str = "DEEPSEEK_BASE_URL";
/// 环境变量名：base URL 简写。
pub const ENV_BASE_URL_ALT: &str = "BASE_URL";
/// 环境变量名：模型。
pub const ENV_MODEL: &str = "SEKAI_ROUTER_MODEL";
/// 环境变量名：思考强度（设置后启用 thinking；low/high/max 等）。
pub const ENV_REASONING_EFFORT: &str = "SEKAI_ROUTER_REASONING_EFFORT";
/// 环境变量名：链路类型（mqtt/stdio/tcp）。
pub const ENV_LINK: &str = "SEKAI_LINK";
/// 环境变量名：MQTT 地址。
pub const ENV_MQTT_ADDR: &str = "SEKAI_MQTT_ADDR";
/// 环境变量名：MQTT 用户名。
pub const ENV_MQTT_USERNAME: &str = "SEKAI_MQTT_USERNAME";
/// 环境变量名：MQTT 密码。
pub const ENV_MQTT_PASSWORD: &str = "SEKAI_MQTT_PASSWORD";
/// 环境变量名：Worker 子进程程序（stdio 链路）。
pub const ENV_WORKER_BIN: &str = "SEKAI_WORKER_BIN";
/// 环境变量名：直连监听地址（tcp 链路）。
pub const ENV_LISTEN_ADDR: &str = "SEKAI_LISTEN_ADDR";
/// 环境变量名：主题根。
pub const ENV_TOPIC_ROOT: &str = "SEKAI_TOPIC_ROOT";
/// 环境变量名：trace 路径。
pub const ENV_TRACE: &str = "SEKAI_ROUTER_TRACE";
/// 环境变量名：最大步数。
pub const ENV_MAX_STEPS: &str = "SEKAI_MAX_STEPS";
/// 环境变量名：保留最近 N 轮工具结果原文（0 = 关闭滚动压缩）。
pub const ENV_CONTEXT_RETAIN_STEPS: &str = "SEKAI_CONTEXT_RETAIN_STEPS";
/// 环境变量名：上下文估算字节预算。
pub const ENV_CONTEXT_BUDGET_BYTES: &str = "SEKAI_CONTEXT_BUDGET_BYTES";
/// 上下文估算字节预算的取值下界（8 KiB）。
pub const MIN_CONTEXT_BUDGET_BYTES: usize = 8 * 1024;
/// 上下文估算字节预算的取值上界（1 MiB）。
pub const MAX_CONTEXT_BUDGET_BYTES: usize = 1024 * 1024;
/// 保留工具结果轮数的取值上界。
pub const MAX_CONTEXT_RETAIN_STEPS: u64 = 16;
/// 环境变量名：DDL。
pub const ENV_DDL_MS: &str = "SEKAI_DDL_MS";
/// 环境变量名：命令超时覆盖。
pub const ENV_TIMEOUT_MS: &str = "SEKAI_TIMEOUT_MS";
/// 环境变量名：等待Worker时间。
pub const ENV_WAIT_WORKER_MS: &str = "SEKAI_WAIT_WORKER_MS";
/// 环境变量名：HTTP 超时。
pub const ENV_HTTP_TIMEOUT_MS: &str = "SEKAI_HTTP_TIMEOUT_MS";
/// 环境变量名：prompt ingress 监听地址（HOST:PORT 或 off）。
pub const ENV_PROMPT_ADDR: &str = "SEKAI_PROMPT_ADDR";
/// 默认 prompt ingress 监听地址（交互与 --serve 模式；批处理默认 off）。
pub const DEFAULT_PROMPT_ADDR: &str = "127.0.0.1:7422";
/// 环境变量名：飞书应用 ID（`--feishu` 必需）。
pub const ENV_FEISHU_APP_ID: &str = "SEKAI_FEISHU_APP_ID";
/// 环境变量名：飞书应用密钥（`--feishu` 必需；Debug 脱敏）。
pub const ENV_FEISHU_APP_SECRET: &str = "SEKAI_FEISHU_APP_SECRET";
/// 环境变量名：飞书开放平台域名。
pub const ENV_FEISHU_DOMAIN: &str = "SEKAI_FEISHU_DOMAIN";
/// 默认飞书开放平台域名（Lark 用 `https://open.larksuite.com`）。
pub const DEFAULT_FEISHU_DOMAIN: &str = "https://open.feishu.cn";
/// 环境变量名：飞书允许的用户 id 列表（逗号分隔 open_id/user_id）。
pub const ENV_FEISHU_ALLOW_USERS: &str = "SEKAI_FEISHU_ALLOW_USERS";
/// 环境变量名：飞书允许的会话 id 列表（逗号分隔 chat_id）。
pub const ENV_FEISHU_ALLOW_CHATS: &str = "SEKAI_FEISHU_ALLOW_CHATS";
/// 环境变量名：飞书 Task 管理员 open_id 列表（逗号分隔）。
pub const ENV_FEISHU_TASK_ADMINS: &str = "SEKAI_FEISHU_TASK_ADMINS";
/// 环境变量名：飞书动态 Task 授权文件（绝对路径）。
pub const ENV_FEISHU_TASK_POLICY_FILE: &str = "SEKAI_FEISHU_TASK_POLICY_FILE";
/// Optional file used to persist private Feishu reminders.
pub const ENV_FEISHU_REMINDER_FILE: &str = "SEKAI_FEISHU_REMINDER_FILE";
/// 环境变量名：慢任务回复「正在处理」（on/off）。
pub const ENV_FEISHU_ACK: &str = "SEKAI_FEISHU_ACK";
/// 环境变量名：每消息 agent 步数上限（1..=32；缺省随全局）。
pub const ENV_FEISHU_MAX_STEPS: &str = "SEKAI_FEISHU_MAX_STEPS";
/// 环境变量名：每会话保留的最近问答轮数（0 = 只注入会话元数据）。
pub const ENV_FEISHU_CONTEXT_TURNS: &str = "SEKAI_FEISHU_CONTEXT_TURNS";
/// 环境变量名：飞书入站图片读取（on/off；默认 off）。
pub const ENV_FEISHU_IMAGE_INPUT: &str = "SEKAI_FEISHU_IMAGE_INPUT";
/// 飞书会话上下文默认保留轮数。
pub const DEFAULT_FEISHU_CONTEXT_TURNS: usize = 8;
/// 环境变量名：图像生成 API base URL（OpenAI 兼容，`SEKAI_IMAGE_*` 三项之一）。
pub const ENV_IMAGE_BASE_URL: &str = "SEKAI_IMAGE_BASE_URL";
/// 环境变量名：图像生成 API key（Debug 脱敏）。
pub const ENV_IMAGE_API_KEY: &str = "SEKAI_IMAGE_API_KEY";
/// 环境变量名：图像生成模型名。
pub const ENV_IMAGE_MODEL: &str = "SEKAI_IMAGE_MODEL";
/// 环境变量名：可选默认图片尺寸（`WIDTHxHEIGHT`）。
pub const ENV_IMAGE_SIZE: &str = "SEKAI_IMAGE_SIZE";

/// Worker 链路类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkMode {
    /// 经 MQTT broker（嵌入式 Worker 链路，需 SEKAI_MQTT_ADDR）。
    #[default]
    Mqtt,
    /// 直连：拉起 Worker 子进程（stdio 管道承载 V1 帧）。
    Stdio,
    /// 直连：监听端口等 Worker 连入（长度前缀 V1 帧）。
    Tcp,
}

impl LinkMode {
    /// 从环境变量/CLI 取值解析。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "mqtt" => Some(Self::Mqtt),
            "stdio" => Some(Self::Stdio),
            "tcp" => Some(Self::Tcp),
            _ => None,
        }
    }

    /// 人读名称。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Mqtt => "mqtt",
            Self::Stdio => "stdio",
            Self::Tcp => "tcp",
        }
    }

    /// 是否为**直连链路**（PC Worker：stdio/tcp）。
    ///
    /// 直连即「PC Worker 形态」（`crate/sekai-worker`，同机进程），与
    /// MQTT 链路的嵌入式 Worker 相对；agent 默认步数上限按此区分。
    pub const fn is_direct(&self) -> bool {
        matches!(self, Self::Stdio | Self::Tcp)
    }
}

/// 配置错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// 缺少必需的环境变量。
    MissingEnv(&'static str),
    /// 环境变量取值非法。
    InvalidEnv {
        /// 变量名。
        name: &'static str,
        /// 原因。
        message: String,
    },
    /// CLI 参数非法。
    InvalidArg(String),
    /// 参数冲突。
    Conflict(String),
    /// 主题根非法。
    Topic(TopicError),
    /// 读取 goal 文件失败。
    Io(String),
    /// 非 dry-run 时必须提供 API key。
    ApiKeyRequired,
}

impl ConfigError {
    /// CLI 退出码：配置错误统一为 2。
    pub fn exit_code(&self) -> i32 {
        2
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingEnv(name) => write!(f, "缺少必需环境变量 {name}"),
            Self::InvalidEnv { name, message } => {
                write!(f, "环境变量 {name} 非法：{message}")
            }
            Self::InvalidArg(message) => write!(f, "参数非法：{message}"),
            Self::Conflict(message) => write!(f, "参数冲突：{message}"),
            Self::Topic(error) => write!(f, "主题根非法：{error}"),
            Self::Io(message) => write!(f, "读取 goal 文件失败：{message}"),
            Self::ApiKeyRequired => write!(
                f,
                "缺少 API key：设置 {ENV_LLM_API_KEY}（或按接口设置 DEEPSEEK_API_KEY / OPENAI_API_KEY / ANTHROPIC_API_KEY；--dry-run/交互会话/--serve 除外）"
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

/// 解析结果。
#[derive(Debug)]
pub enum Parsed {
    /// 打印帮助后退出。
    Help,
    /// 打印版本后退出。
    Version,
    /// 运行。
    Run(Box<Config>),
}

/// 运行配置。
#[derive(Clone)]
pub struct Config {
    /// 自然语言目标（dry-run/交互模式可空）。
    pub goal: Option<String>,
    /// LLM API 形态（默认 DeepSeek；由 `SEKAI_LLM_API` / `--api` 选择）。
    pub api: LlmApi,
    /// LLM API key（dry-run/交互模式可空）。
    pub api_key: Option<String>,
    /// API base URL（不含具体端点路径；Anthropic 允许末尾带 /v1）。
    pub base_url: String,
    /// 模型名。
    pub model: String,
    /// 思考强度（`SEKAI_ROUTER_REASONING_EFFORT`）：`Some` 时启用 thinking；
    /// 取值经 DeepSeek 映射（minimal/low/medium/high/xhigh/max/ultra）。
    pub reasoning_effort: Option<String>,
    /// 链路类型（mqtt/stdio/tcp）。
    pub link: LinkMode,
    /// MQTT broker 端点（link=mqtt 时必需，批处理模式缺失即报错）。
    pub mqtt: Option<Endpoint>,
    /// MQTT 用户名。
    pub mqtt_username: Option<String>,
    /// MQTT 密码。
    pub mqtt_password: Option<String>,
    /// stdio 链路拉起的 Worker 程序。
    pub worker_bin: String,
    /// stdio 链路追加到 Worker 的参数（--worker-arg 可重复）。
    pub worker_args: Vec<String>,
    /// tcp 链路监听地址。
    pub listen_addr: String,
    /// 主题根。
    pub topic_root: TopicRoot,
    /// agent 最大步数；`None` = 不设上限。
    ///
    /// 取值规则：`--max-steps`/`SEKAI_MAX_STEPS` 显式给出 → 两类链路都用该值；
    /// 未给出时按链路区分——直连 PC Worker（stdio/tcp）为 `None`（不设上限），
    /// 非 PC Worker（MQTT/嵌入式）保留 [`DEFAULT_MAX_STEPS`]。
    pub max_steps: Option<u32>,
    /// 保留最近 N 轮工具结果原文；更早的压缩为紧凑占位（`0` = 关闭）。
    pub context_retain_steps: u32,
    /// 上下文估算字节预算；超过即结束本轮（见 `agent::AgentStatus::ContextBudget`）。
    pub context_budget_bytes: usize,
    /// 默认 DDL。
    pub ddl_ms: u32,
    /// 命令超时覆盖（毫秒）。
    pub timeout_ms: Option<u64>,
    /// HTTP 超时。
    pub http_timeout_ms: u64,
    /// 等待Worker上线时间。
    pub wait_worker_ms: u64,
    /// Worker过滤器。
    pub worker_filter: Option<String>,
    /// 是否允许 GPIO 写。
    pub allow_write: bool,
    /// 是否允许 Task（`--allow-tasks`，全开）。
    pub allow_tasks: bool,
    /// Task 精确授权名单（`--allow-task NAME`，可重复；与 `--allow-tasks` 互斥）。
    pub allowed_tasks: Vec<String>,
    /// 是否允许管理工具。
    pub allow_admin: bool,
    /// 是否输出 JSON。
    pub json: bool,
    /// 是否只列出Worker（不调用 LLM）。
    pub dry_run: bool,
    /// 交互模式（REPL）：无 goal 且非 dry-run 时自动启用。
    pub interactive: bool,
    /// 全屏 TUI 前端（ratatui）：蕴含 interactive；非 TTY 时回退行式 REPL。
    pub tui: bool,
    /// 无头 JSONL 服务模式：stdin 读请求、stdout 只写 JSONL（DSH 插件
    /// 驱动）；链路操作不调用 LLM、不需要 API key（v1.1 `prompt` 方法
    /// 需要），与 --goal/--goal-file/--tui/-i/--dry-run 互斥。
    pub serve: bool,
    /// 飞书对话入口（`--feishu`）：长连接事件泵 + REST 回复的第 4 前端
    /// （docs/sekai-feishu.md）；与 --serve/--tui/-i/--goal/--goal-file/
    /// --dry-run 互斥，链路未显式指定时默认 tcp，prompt ingress 默认 off。
    pub feishu: bool,
    /// 飞书入口配置（`SEKAI_FEISHU_*`；凭据仅在 `--feishu` 时要求非空）。
    pub feishu_config: FeishuConfig,
    /// 图像生成配置（`SEKAI_IMAGE_*`；缺省 = 关闭飞书 `generate_image` 工具）。
    pub image: Option<ImageConfig>,
    /// link 是否被显式指定（`SEKAI_LINK` 或 `--link`）；feishu 形态据此
    /// 决定是否覆盖为默认 tcp。
    link_explicit: bool,
    /// base URL 是否由 CLI `--base-url` 显式指定（`--api` 改写时保留）。
    base_url_cli: bool,
    /// 模型名是否由 CLI `--model` 显式指定（`--api` 改写时保留）。
    model_cli: bool,
    /// 环境变量里的 LLM 凭据/地址候选（`--api` 改写时按新接口重算，Debug 不输出）。
    llm_sources: LlmEnvSources,
    /// 步数上限是否被显式指定（`SEKAI_MAX_STEPS` 或 `--max-steps`）；未指定
    /// 时 apply_args 末尾按最终链路重算默认值。
    max_steps_explicit: bool,
    /// prompt ingress 监听地址（HOST:PORT）；None = 关闭。
    ///
    /// 默认：交互（REPL/TUI）与 --serve 模式取 [`DEFAULT_PROMPT_ADDR`]，
    /// 批处理（--goal）模式默认 off（进程短命，不常驻通道）；
    /// `--prompt-addr off` / `SEKAI_PROMPT_ADDR=off` 显式关闭。
    pub prompt_addr: Option<String>,
    /// trace 路径。
    pub trace_path: Option<PathBuf>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("goal", &self.goal)
            .field("api", &self.api.as_str())
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("link", &self.link.as_str())
            .field("mqtt", &self.mqtt)
            .field("mqtt_username", &self.mqtt_username)
            .field(
                "mqtt_password",
                &self.mqtt_password.as_ref().map(|_| "<redacted>"),
            )
            .field("worker_bin", &self.worker_bin)
            .field("worker_args", &self.worker_args)
            .field("listen_addr", &self.listen_addr)
            .field("topic_root", &self.topic_root)
            .field("max_steps", &self.max_steps)
            .field("context_retain_steps", &self.context_retain_steps)
            .field("context_budget_bytes", &self.context_budget_bytes)
            .field("ddl_ms", &self.ddl_ms)
            .field("timeout_ms", &self.timeout_ms)
            .field("http_timeout_ms", &self.http_timeout_ms)
            .field("wait_worker_ms", &self.wait_worker_ms)
            .field("worker_filter", &self.worker_filter)
            .field("allow_write", &self.allow_write)
            .field("allow_tasks", &self.allow_tasks)
            .field("allowed_tasks", &self.allowed_tasks)
            .field("allow_admin", &self.allow_admin)
            .field("json", &self.json)
            .field("dry_run", &self.dry_run)
            .field("interactive", &self.interactive)
            .field("tui", &self.tui)
            .field("serve", &self.serve)
            .field("feishu", &self.feishu)
            .field("feishu_config", &self.feishu_config)
            .field("image", &self.image)
            .field("prompt_addr", &self.prompt_addr)
            .field("trace_path", &self.trace_path)
            .finish()
    }
}

/// 环境变量中的 LLM 凭据/地址候选（不参与 Debug 输出）。
#[derive(Clone, Default)]
struct LlmEnvSources {
    api_key_generic: Option<String>,
    api_key_deepseek: Option<String>,
    api_key_openai: Option<String>,
    api_key_anthropic: Option<String>,
    api_key_legacy: Option<String>,
    base_url_generic: Option<String>,
    base_url_deepseek: Option<String>,
    base_url_openai: Option<String>,
    base_url_anthropic: Option<String>,
    base_url_legacy: Option<String>,
    model: Option<String>,
}

impl LlmEnvSources {
    fn from_env_map(env: &HashMap<String, String>) -> Self {
        Self {
            api_key_generic: env_string(env, &[ENV_LLM_API_KEY]),
            api_key_deepseek: env_string(env, &[ENV_API_KEY]),
            api_key_openai: env_string(env, &[ENV_OPENAI_API_KEY]),
            api_key_anthropic: env_string(env, &[ENV_ANTHROPIC_API_KEY]),
            api_key_legacy: env_string(env, &[ENV_API_KEY_ALT]),
            base_url_generic: env_string(env, &[ENV_LLM_BASE_URL]),
            base_url_deepseek: env_string(env, &[ENV_BASE_URL]),
            base_url_openai: env_string(env, &[ENV_OPENAI_BASE_URL]),
            base_url_anthropic: env_string(env, &[ENV_ANTHROPIC_BASE_URL]),
            base_url_legacy: env_string(env, &[ENV_BASE_URL_ALT]),
            model: env_string(env, &[ENV_MODEL, ENV_LLM_MODEL]),
        }
    }

    fn api_key(&self, api: LlmApi) -> Option<String> {
        if let Some(value) = &self.api_key_generic {
            return Some(value.clone());
        }
        let specific = match api {
            LlmApi::DeepSeek => &self.api_key_deepseek,
            LlmApi::OpenAi | LlmApi::OpenAiResponses => &self.api_key_openai,
            LlmApi::Anthropic => &self.api_key_anthropic,
        };
        if let Some(value) = specific {
            return Some(value.clone());
        }
        self.api_key_legacy.clone()
    }

    fn base_url(&self, api: LlmApi) -> String {
        if let Some(value) = &self.base_url_generic {
            return value.clone();
        }
        let specific = match api {
            LlmApi::DeepSeek => &self.base_url_deepseek,
            LlmApi::OpenAi | LlmApi::OpenAiResponses => &self.base_url_openai,
            LlmApi::Anthropic => &self.base_url_anthropic,
        };
        if let Some(value) = specific {
            return value.clone();
        }
        if let Some(value) = &self.base_url_legacy {
            return value.clone();
        }
        String::from(api.default_base_url())
    }

    fn model(&self, api: LlmApi) -> String {
        self.model
            .clone()
            .unwrap_or_else(|| String::from(api.default_model()))
    }
}

/// 解析接口形态：显式 `SEKAI_LLM_API` 优先；否则按提供方专用变量/通用变量推断，
/// 都未设置时沿用默认 DeepSeek（兼容旧配置）。
fn detect_llm_api(env: &HashMap<String, String>) -> Result<LlmApi, ConfigError> {
    if let Some(value) = env_string(env, &[ENV_LLM_API]) {
        return LlmApi::parse(&value).ok_or_else(|| ConfigError::InvalidEnv {
            name: ENV_LLM_API,
            message: format!("必须是 deepseek/openai/openai-responses/anthropic：{value}"),
        });
    }
    if env_string(env, &[ENV_API_KEY, ENV_BASE_URL]).is_some() {
        return Ok(LlmApi::DeepSeek);
    }
    if env_string(env, &[ENV_ANTHROPIC_API_KEY, ENV_ANTHROPIC_BASE_URL]).is_some() {
        return Ok(LlmApi::Anthropic);
    }
    if env_string(env, &[ENV_OPENAI_API_KEY, ENV_OPENAI_BASE_URL]).is_some() {
        return Ok(LlmApi::OpenAi);
    }
    if env_string(env, &[ENV_LLM_API_KEY, ENV_LLM_BASE_URL, ENV_LLM_MODEL]).is_some() {
        if let Some(base) = env_string(env, &[ENV_LLM_BASE_URL]) {
            let lower = base.to_ascii_lowercase();
            if lower.contains("anthropic") || lower.contains("claude") {
                return Ok(LlmApi::Anthropic);
            }
            if lower.contains("deepseek") {
                return Ok(LlmApi::DeepSeek);
            }
        }
        return Ok(LlmApi::OpenAi);
    }
    Ok(DEFAULT_API)
}

impl Config {
    /// 从当前进程环境构造配置（不含 goal）。
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_env_map(&current_env())
    }

    /// 从给定环境构造配置（测试用）。
    ///
    /// `SEKAI_MQTT_ADDR` 不再是硬性要求：仅当链路为 mqtt 且非交互模式时
    /// 由 [`Config::apply_args`] 末尾校验（stdio/tcp 直连链路不需要 broker）。
    pub fn from_env_map(env: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let mqtt = match env_string(env, &[ENV_MQTT_ADDR]) {
            Some(text) => {
                Some(
                    Endpoint::parse(&text).map_err(|error| ConfigError::InvalidEnv {
                        name: ENV_MQTT_ADDR,
                        message: error.to_string(),
                    })?,
                )
            }
            None => None,
        };
        let link = match env_string(env, &[ENV_LINK]) {
            Some(text) => LinkMode::parse(&text).ok_or(ConfigError::InvalidEnv {
                name: ENV_LINK,
                message: format!("必须是 mqtt/stdio/tcp：{text}"),
            })?,
            None => LinkMode::default(),
        };
        let link_explicit = env_string(env, &[ENV_LINK]).is_some();
        let worker_bin =
            env_string(env, &[ENV_WORKER_BIN]).unwrap_or_else(|| String::from(DEFAULT_WORKER_BIN));
        let listen_addr = env_string(env, &[ENV_LISTEN_ADDR])
            .unwrap_or_else(|| String::from(DEFAULT_LISTEN_ADDR));
        let topic_text =
            env_string(env, &[ENV_TOPIC_ROOT]).unwrap_or_else(|| String::from(DEFAULT_TOPIC_ROOT));
        let topic_root = TopicRoot::new(topic_text).map_err(ConfigError::Topic)?;
        let api = detect_llm_api(env)?;
        let llm_sources = LlmEnvSources::from_env_map(env);
        let base_url = llm_sources.base_url(api);
        validate_base_url(&base_url)?;
        let model = llm_sources.model(api);
        let reasoning_effort = match env_string(env, &[ENV_REASONING_EFFORT]) {
            Some(value) => {
                let normalized = value.trim().to_ascii_lowercase();
                if normalized.is_empty() {
                    None
                } else if matches!(
                    normalized.as_str(),
                    "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
                ) {
                    Some(normalized)
                } else {
                    return Err(ConfigError::InvalidEnv {
                        name: ENV_REASONING_EFFORT,
                        message: format!("必须是 minimal/low/medium/high/xhigh/max/ultra：{value}"),
                    });
                }
            }
            None => None,
        };
        let api_key = llm_sources.api_key(api);
        // 显式值优先（两类链路同值）；未显式给出时按链路取默认：
        // 直连 PC Worker 不设上限，MQTT/嵌入式 Worker 保留 DEFAULT_MAX_STEPS。
        let max_steps_env = env_u64(env, ENV_MAX_STEPS)?;
        let max_steps_explicit = max_steps_env.is_some();
        let max_steps = match max_steps_env {
            Some(value) => {
                if !(1..=64).contains(&value) {
                    return Err(ConfigError::InvalidEnv {
                        name: ENV_MAX_STEPS,
                        message: String::from("必须在 1..=64"),
                    });
                }
                Some(value as u32)
            }
            None => default_max_steps_for(link),
        };
        let context_retain_steps = match env_u64(env, ENV_CONTEXT_RETAIN_STEPS)? {
            Some(value) => {
                if value > MAX_CONTEXT_RETAIN_STEPS {
                    return Err(ConfigError::InvalidEnv {
                        name: ENV_CONTEXT_RETAIN_STEPS,
                        message: format!("必须在 0..={MAX_CONTEXT_RETAIN_STEPS}"),
                    });
                }
                value as u32
            }
            None => DEFAULT_CONTEXT_RETAIN_STEPS,
        };
        let context_budget_bytes =
            env_u64(env, ENV_CONTEXT_BUDGET_BYTES)?.unwrap_or(DEFAULT_CONTEXT_BUDGET_BYTES as u64);
        if !(MIN_CONTEXT_BUDGET_BYTES as u64..=MAX_CONTEXT_BUDGET_BYTES as u64)
            .contains(&context_budget_bytes)
        {
            return Err(ConfigError::InvalidEnv {
                name: ENV_CONTEXT_BUDGET_BYTES,
                message: format!("必须在 {MIN_CONTEXT_BUDGET_BYTES}..={MAX_CONTEXT_BUDGET_BYTES}"),
            });
        }
        let context_budget_bytes = context_budget_bytes as usize;
        let ddl_ms = env_u64(env, ENV_DDL_MS)?.unwrap_or(u64::from(DEFAULT_DDL_MS));
        if ddl_ms > u64::from(MAX_DDL_MS) {
            return Err(ConfigError::InvalidEnv {
                name: ENV_DDL_MS,
                message: format!("不能超过 {MAX_DDL_MS}"),
            });
        }
        let timeout_ms = match env_u64(env, ENV_TIMEOUT_MS)? {
            Some(0) => {
                return Err(ConfigError::InvalidEnv {
                    name: ENV_TIMEOUT_MS,
                    message: String::from("必须大于 0"),
                });
            }
            value => value,
        };
        let http_timeout_ms = env_u64(env, ENV_HTTP_TIMEOUT_MS)?.unwrap_or(DEFAULT_HTTP_TIMEOUT_MS);
        if !(1_000..=600_000).contains(&http_timeout_ms) {
            return Err(ConfigError::InvalidEnv {
                name: ENV_HTTP_TIMEOUT_MS,
                message: String::from("必须在 1000..=600000"),
            });
        }
        let wait_worker_ms = env_u64(env, ENV_WAIT_WORKER_MS)?.unwrap_or(DEFAULT_WAIT_WORKER_MS);
        let feishu_config = FeishuConfig::from_env_map(env)?;
        let image = ImageConfig::from_env_map(env)?;
        Ok(Self {
            goal: None,
            api,
            api_key,
            base_url,
            model,
            reasoning_effort,
            link,
            mqtt,
            mqtt_username: env_string(env, &[ENV_MQTT_USERNAME]),
            mqtt_password: env_string(env, &[ENV_MQTT_PASSWORD]),
            worker_bin,
            worker_args: Vec::new(),
            listen_addr,
            topic_root,
            max_steps,
            context_retain_steps,
            context_budget_bytes,
            ddl_ms: ddl_ms as u32,
            timeout_ms,
            http_timeout_ms,
            wait_worker_ms,
            worker_filter: None,
            allow_write: false,
            allow_tasks: false,
            allowed_tasks: Vec::new(),
            allow_admin: false,
            json: false,
            dry_run: false,
            interactive: false,
            tui: false,
            serve: false,
            feishu: false,
            feishu_config,
            image,
            link_explicit,
            base_url_cli: false,
            model_cli: false,
            llm_sources,
            max_steps_explicit,
            // 环境变量原始值（可为 off）；apply_args 里统一校验并按运行形态
            // 决定默认值。
            prompt_addr: env_string(env, &[ENV_PROMPT_ADDR]),
            trace_path: env_string(env, &[ENV_TRACE]).map(PathBuf::from),
        })
    }

    /// 应用 CLI 参数。
    pub fn apply_args(&mut self, args: &[String]) -> Result<(), ConfigError> {
        let mut goal: Option<String> = None;
        let mut goal_file: Option<PathBuf> = None;
        // 精确授权名单：按出现顺序收集，循环结束后统一校验（去重/上限）。
        let mut allowed_tasks: Vec<String> = Vec::new();
        let mut index = 0;
        while index < args.len() {
            let arg = args[index].as_str();
            let mut take_value = |name: &str| -> Result<String, ConfigError> {
                index += 1;
                args.get(index)
                    .cloned()
                    .ok_or_else(|| ConfigError::InvalidArg(format!("{name} 缺少取值")))
            };
            match arg {
                "--goal" => {
                    if goal.is_some() {
                        return Err(ConfigError::Conflict(String::from("--goal 重复")));
                    }
                    goal = Some(take_value("--goal")?);
                }
                "--link" => {
                    let value = take_value("--link")?;
                    self.link = LinkMode::parse(&value).ok_or(ConfigError::InvalidArg(format!(
                        "--link 不支持 {value:?}（可选 mqtt/stdio/tcp）"
                    )))?;
                    self.link_explicit = true;
                }
                "--worker-bin" => {
                    let value = take_value("--worker-bin")?;
                    if value.trim().is_empty() {
                        return Err(ConfigError::InvalidArg(String::from(
                            "--worker-bin 不能为空",
                        )));
                    }
                    self.worker_bin = value;
                }
                "--worker-arg" => {
                    self.worker_args.push(take_value("--worker-arg")?);
                }
                "--listen" => {
                    let value = take_value("--listen")?;
                    Endpoint::parse(&value).map_err(|error| {
                        ConfigError::InvalidArg(format!("--listen 非法：{error}"))
                    })?;
                    self.listen_addr = value;
                }
                "--goal-file" => {
                    if goal_file.is_some() {
                        return Err(ConfigError::Conflict(String::from("--goal-file 重复")));
                    }
                    goal_file = Some(PathBuf::from(take_value("--goal-file")?));
                }
                "--worker" => {
                    let value = take_value("--worker")?;
                    validate_worker_id(&value).map_err(|message| {
                        ConfigError::InvalidArg(format!("--worker 非法：{message}"))
                    })?;
                    self.worker_filter = Some(value);
                }
                "--api" => {
                    let value = take_value("--api")?;
                    let api = LlmApi::parse(&value).ok_or_else(|| {
                        ConfigError::InvalidArg(format!(
                            "--api 不支持 {value:?}（可选 deepseek/openai/openai-responses/anthropic）"
                        ))
                    })?;
                    self.api = api;
                    self.api_key = self.llm_sources.api_key(api);
                    if !self.base_url_cli {
                        let base_url = self.llm_sources.base_url(api);
                        validate_base_url(&base_url)?;
                        self.base_url = base_url;
                    }
                    if !self.model_cli {
                        self.model = self.llm_sources.model(api);
                    }
                }
                "--model" => {
                    let value = take_value("--model")?;
                    if value.trim().is_empty() {
                        return Err(ConfigError::InvalidArg(String::from("--model 不能为空")));
                    }
                    self.model = value;
                    self.model_cli = true;
                }
                "--base-url" => {
                    let value = take_value("--base-url")?;
                    validate_base_url(&value)?;
                    self.base_url = value;
                    self.base_url_cli = true;
                }
                "--max-steps" => {
                    let value = parse_u64("--max-steps", &take_value("--max-steps")?)?;
                    if !(1..=64).contains(&value) {
                        return Err(ConfigError::InvalidArg(String::from(
                            "--max-steps 必须在 1..=64",
                        )));
                    }
                    self.max_steps = Some(value as u32);
                    self.max_steps_explicit = true;
                }
                "--ddl-ms" => {
                    let value = parse_u64("--ddl-ms", &take_value("--ddl-ms")?)?;
                    if value > u64::from(MAX_DDL_MS) {
                        return Err(ConfigError::InvalidArg(format!(
                            "--ddl-ms 不能超过 {MAX_DDL_MS}"
                        )));
                    }
                    self.ddl_ms = value as u32;
                }
                "--timeout-ms" => {
                    let value = parse_u64("--timeout-ms", &take_value("--timeout-ms")?)?;
                    if value == 0 {
                        return Err(ConfigError::InvalidArg(String::from(
                            "--timeout-ms 必须大于 0",
                        )));
                    }
                    self.timeout_ms = Some(value);
                }
                "--wait-worker-ms" => {
                    let value = parse_u64("--wait-worker-ms", &take_value("--wait-worker-ms")?)?;
                    self.wait_worker_ms = value;
                }
                "--trace" => {
                    let value = take_value("--trace")?;
                    if value.trim().is_empty() {
                        return Err(ConfigError::InvalidArg(String::from("--trace 不能为空")));
                    }
                    self.trace_path = Some(PathBuf::from(value));
                }
                "--allow-write" => self.allow_write = true,
                "--allow-tasks" => self.allow_tasks = true,
                "--allow-task" => {
                    allowed_tasks.push(take_value("--allow-task")?);
                }
                "--allow-admin" => self.allow_admin = true,
                "--json" => self.json = true,
                "--dry-run" => self.dry_run = true,
                "--serve" => self.serve = true,
                "--feishu" => self.feishu = true,
                "--prompt-addr" => {
                    let value = take_value("--prompt-addr")?;
                    if value.trim().is_empty() {
                        return Err(ConfigError::InvalidArg(String::from(
                            "--prompt-addr 不能为空（HOST:PORT 或 off）",
                        )));
                    }
                    self.prompt_addr = Some(value);
                }
                "-i" | "--interactive" => self.interactive = true,
                "--tui" => {
                    // 全屏 TUI 蕴含交互会话；其余交互语义（goal 互斥等）复用
                    // interactive 的校验路径。
                    self.tui = true;
                    self.interactive = true;
                }
                "-h" | "--help" | "--version" => {
                    return Err(ConfigError::InvalidArg(format!(
                        "{arg} 应在解析配置之前处理"
                    )));
                }
                other => {
                    return Err(ConfigError::InvalidArg(format!("未知参数 {other}")));
                }
            }
            index += 1;
        }
        if goal.is_some() && goal_file.is_some() {
            return Err(ConfigError::Conflict(String::from(
                "--goal 与 --goal-file 二选一",
            )));
        }
        // Task 授权：全开与精确名单互斥，避免「以为只开了两个、其实全开」。
        if self.allow_tasks && !allowed_tasks.is_empty() {
            return Err(ConfigError::Conflict(String::from(
                "--allow-tasks 与 --allow-task 互斥（全开或精确授权，二选一）",
            )));
        }
        self.allowed_tasks = normalize_task_names(&allowed_tasks)
            .map_err(|message| ConfigError::InvalidArg(format!("--allow-task 非法：{message}")))?;
        // 前端互斥（一次只允许一种）：--serve / --feishu / 交互（--tui/-i）/
        // 批处理（--goal/--goal-file/--dry-run）。
        let mut frontends: Vec<&str> = Vec::new();
        if self.serve {
            frontends.push("--serve");
        }
        if self.feishu {
            frontends.push("--feishu");
        }
        if self.tui {
            frontends.push("--tui");
        } else if self.interactive {
            frontends.push("-i/--interactive");
        }
        if goal.is_some() || goal_file.is_some() || self.dry_run {
            frontends.push("--goal/--goal-file/--dry-run");
        }
        if frontends.len() > 1 {
            return Err(ConfigError::Conflict(format!(
                "{} 互斥（一次只允许一种前端形态）",
                frontends.join("/")
            )));
        }
        if let Some(path) = goal_file {
            let text = std::fs::read_to_string(&path)
                .map_err(|error| ConfigError::Io(format!("{}：{error}", path.display())))?;
            let text = text.trim();
            if text.is_empty() {
                return Err(ConfigError::Io(format!("{} 内容为空", path.display())));
            }
            goal = Some(String::from(text));
        }
        if let Some(goal) = goal {
            // goal+交互的冲突已由上方前端互斥检查拦截。
            self.goal = Some(goal);
        } else if !self.dry_run && !self.serve && !self.feishu {
            // 无 goal 且非 dry-run/serve/feishu：进入交互 REPL，而非报错。
            self.interactive = true;
        }
        // prompt ingress 地址：显式值（CLI 覆盖环境变量）校验后生效；
        // 未显式给出时按运行形态取默认（交互/--serve 开、批处理 off）。
        // 运行形态（serve/interactive）到此处已定。
        match self.prompt_addr.take().as_deref() {
            Some("off") | Some("OFF") => {
                self.prompt_addr = None;
            }
            Some(text) => {
                validate_prompt_addr(text)?;
                self.prompt_addr = Some(String::from(text));
            }
            None => {
                self.prompt_addr = if self.serve || self.interactive {
                    Some(String::from(DEFAULT_PROMPT_ADDR))
                } else {
                    None
                };
            }
        }
        // --feishu：凭据必需；链路未显式指定时默认 tcp（常驻服务，等
        // Worker 连入最自然；显式 --link/SEKAI_LINK 尊重用户选择）。
        if self.feishu {
            if self.feishu_config.app_id.trim().is_empty() {
                return Err(ConfigError::MissingEnv(ENV_FEISHU_APP_ID));
            }
            if self.feishu_config.app_secret.trim().is_empty() {
                return Err(ConfigError::MissingEnv(ENV_FEISHU_APP_SECRET));
            }
            if !self.link_explicit {
                self.link = LinkMode::Tcp;
            }
        }
        // 链路可能刚被改写（--link，或 --feishu 缺省 tcp）：步数上限未显式
        // 给出时按最终链路重算默认值（直连 PC Worker 不设上限，MQTT 12）。
        if !self.max_steps_explicit {
            self.max_steps = default_max_steps_for(self.link);
        }
        if !self.dry_run
            && !self.interactive
            && !self.serve
            && !self.feishu
            && self
                .api_key
                .as_deref()
                .unwrap_or_default()
                .trim()
                .is_empty()
        {
            return Err(ConfigError::ApiKeyRequired);
        }
        if self.link == LinkMode::Mqtt && self.mqtt.is_none() && !self.interactive && !self.serve {
            return Err(ConfigError::MissingEnv(ENV_MQTT_ADDR));
        }
        Ok(())
    }

    /// 命令行显示的模型名（--model 可能覆盖）。
    pub fn effective_model(&self) -> &str {
        &self.model
    }

    /// 步数上限是否被显式指定（`--max-steps`/`SEKAI_MAX_STEPS`）。
    ///
    /// `false` 表示 `max_steps` 是按启动链路推出的默认值；前端在运行期改写
    /// 链路时应据此重新用 [`default_max_steps_for`] 取值。
    pub fn max_steps_explicit(&self) -> bool {
        self.max_steps_explicit
    }

    /// 目标文本；缺失时返回空串。
    pub fn goal_text(&self) -> &str {
        self.goal.as_deref().unwrap_or_default()
    }

    /// 本次运行要用的上下文治理策略（各前端构造 `AgentConfig` 时复用）。
    pub fn context_policy(&self) -> ContextPolicy {
        ContextPolicy {
            retain_steps: self.context_retain_steps,
            budget_bytes: self.context_budget_bytes,
        }
    }
}

/// 只有显式配置管理员及绝对持久化路径时才启用飞书 `/task` 管理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeishuTaskAdminConfig {
    /// 管理员的应用级 open_id（另须通过普通消息 allowlist）。
    pub open_ids: Vec<String>,
    /// 本实例独占的动态授权文件。
    pub policy_file: PathBuf,
}

impl FeishuTaskAdminConfig {
    fn from_env_map(env: &HashMap<String, String>) -> Result<Option<Self>, ConfigError> {
        if !env.contains_key(ENV_FEISHU_TASK_ADMINS)
            && !env.contains_key(ENV_FEISHU_TASK_POLICY_FILE)
        {
            return Ok(None);
        }
        let mut open_ids = parse_id_list(env, ENV_FEISHU_TASK_ADMINS)?;
        if open_ids.is_empty()
            || open_ids.iter().any(|id| {
                id.strip_prefix("ou_").is_none_or(|suffix| {
                    suffix.is_empty()
                        || !suffix
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                })
            })
        {
            return Err(ConfigError::InvalidEnv {
                name: ENV_FEISHU_TASK_ADMINS,
                message: String::from("须与策略文件成对配置，并填写显式的 ou_ 开头 open_id"),
            });
        }
        open_ids.sort_unstable();
        open_ids.dedup();
        let policy_file = PathBuf::from(
            env_string(env, &[ENV_FEISHU_TASK_POLICY_FILE])
                .ok_or(ConfigError::MissingEnv(ENV_FEISHU_TASK_POLICY_FILE))?,
        );
        if !policy_file.is_absolute() || policy_file.file_name().is_none() {
            return Err(ConfigError::InvalidEnv {
                name: ENV_FEISHU_TASK_POLICY_FILE,
                message: String::from("必须是绝对文件路径"),
            });
        }
        Ok(Some(Self {
            open_ids,
            policy_file,
        }))
    }
}

/// 飞书入口配置（`SEKAI_FEISHU_*`，docs/sekai-feishu.md §8）。
///
/// 安全约束：凭据只从环境变量读取、Debug 脱敏、不落盘；allowlist 默认
/// 拒绝且禁通配（`*` 直接配置错误）。结构校验（domain 协议、ack 取值、
/// max_steps 范围）在 [`FeishuConfig::from_env_map`] 无条件执行；
/// 「app_id/secret 必需」由 [`Config::apply_args`] 按 `--feishu` 形态判定。
#[derive(Clone, PartialEq, Eq)]
pub struct FeishuConfig {
    /// 应用 ID（`cli_` 开头）。
    pub app_id: String,
    /// 应用密钥。
    pub app_secret: String,
    /// 开放平台域名（必须 `https://`；Lark 用 `https://open.larksuite.com`）。
    pub domain: String,
    /// 允许的用户 id 列表（open_id/user_id 混排；空 = 全拒）。
    pub allow_users: Vec<String>,
    /// 允许的会话 id 列表（chat_id；p2p 与群聊皆查；空 = 全拒）。
    pub allow_chats: Vec<String>,
    /// 可选的飞书动态 Task 管理配置。
    pub task_admin: Option<FeishuTaskAdminConfig>,
    /// An absolute file path enables private reminders.
    pub reminder_file: Option<PathBuf>,
    /// 慢任务回复「正在处理」（默认开）。
    pub ack: bool,
    /// 每消息 agent 步数上限（None = 随全局 `SEKAI_MAX_STEPS`）。
    pub max_steps: Option<u32>,
    /// 每会话保留的最近问答轮数（0 = 只注入会话元数据，不保留历史）。
    pub context_turns: usize,
    /// 是否读取用户发送/引用的飞书图片并作为多模态输入交给 LLM。
    pub image_input: bool,
}

impl fmt::Debug for FeishuConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FeishuConfig")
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
            .finish()
    }
}

impl FeishuConfig {
    /// 从环境构造（含结构校验；见类型文档）。
    pub fn from_env_map(env: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let app_id = env_string(env, &[ENV_FEISHU_APP_ID]).unwrap_or_default();
        let app_secret = env_string(env, &[ENV_FEISHU_APP_SECRET]).unwrap_or_default();
        let domain = env_string(env, &[ENV_FEISHU_DOMAIN])
            .unwrap_or_else(|| String::from(DEFAULT_FEISHU_DOMAIN));
        if !domain.starts_with("https://") {
            return Err(ConfigError::InvalidEnv {
                name: ENV_FEISHU_DOMAIN,
                message: format!(
                    "必须以 https:// 开头（Lark 用 https://open.larksuite.com）：{domain}"
                ),
            });
        }
        let allow_users = parse_id_list(env, ENV_FEISHU_ALLOW_USERS)?;
        let allow_chats = parse_id_list(env, ENV_FEISHU_ALLOW_CHATS)?;
        let ack = match env_string(env, &[ENV_FEISHU_ACK]).as_deref() {
            None => true,
            Some("on") | Some("ON") => true,
            Some("off") | Some("OFF") => false,
            Some(other) => {
                return Err(ConfigError::InvalidEnv {
                    name: ENV_FEISHU_ACK,
                    message: format!("必须为 on/off：{other}"),
                });
            }
        };
        let max_steps = match env_u64(env, ENV_FEISHU_MAX_STEPS)? {
            None => None,
            Some(value) => {
                if !(1..=32).contains(&value) {
                    return Err(ConfigError::InvalidEnv {
                        name: ENV_FEISHU_MAX_STEPS,
                        message: String::from("必须在 1..=32"),
                    });
                }
                Some(value as u32)
            }
        };
        let context_turns = match env_u64(env, ENV_FEISHU_CONTEXT_TURNS)? {
            None => DEFAULT_FEISHU_CONTEXT_TURNS,
            Some(value) => {
                if value > 50 {
                    return Err(ConfigError::InvalidEnv {
                        name: ENV_FEISHU_CONTEXT_TURNS,
                        message: String::from("必须在 0..=50（0 关闭多轮记忆）"),
                    });
                }
                value as usize
            }
        };
        let image_input = match env_string(env, &[ENV_FEISHU_IMAGE_INPUT]).as_deref() {
            None | Some("off") | Some("OFF") => false,
            Some("on") | Some("ON") => true,
            Some(other) => {
                return Err(ConfigError::InvalidEnv {
                    name: ENV_FEISHU_IMAGE_INPUT,
                    message: format!("必须为 on/off：{other}"),
                });
            }
        };
        let task_admin = FeishuTaskAdminConfig::from_env_map(env)?;
        let reminder_file = env_string(env, &[ENV_FEISHU_REMINDER_FILE]).map(PathBuf::from);
        if reminder_file.as_ref().is_some_and(|path| {
            !path.is_absolute()
                || path.file_name().is_none()
                || task_admin
                    .as_ref()
                    .is_some_and(|admin| admin.policy_file == *path)
        }) {
            return Err(ConfigError::InvalidEnv {
                name: ENV_FEISHU_REMINDER_FILE,
                message: String::from("必须指定独立的绝对文件路径"),
            });
        }
        Ok(Self {
            app_id,
            app_secret,
            domain,
            allow_users,
            allow_chats,
            task_admin,
            reminder_file,
            ack,
            max_steps,
            context_turns,
            image_input,
        })
    }
}

/// 图片生成配置（`SEKAI_IMAGE_*`，OpenAI 兼容 Images API）。
///
/// `BASE_URL` / `API_KEY` / `MODEL` 三项要么全部缺省（关闭绘图工具），要么
/// 全部非空；只配置一部分时启动即报错。`SIZE` 可选，格式为 `WIDTHxHEIGHT`
/// （每边 64..=4096）。凭据只从环境变量读取，Debug 输出脱敏。
#[derive(Clone, PartialEq, Eq)]
pub struct ImageConfig {
    /// OpenAI 兼容 API base URL（无尾斜杠）。
    pub base_url: String,
    /// 图像生成 API key。
    pub api_key: String,
    /// 图像生成模型名。
    pub model: String,
    /// 可选默认尺寸（`WIDTHxHEIGHT`）。
    pub size: Option<String>,
}

impl fmt::Debug for ImageConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            .field("size", &self.size)
            .finish()
    }
}

impl ImageConfig {
    /// 从环境构造；三项必需变量全空返回 `Ok(None)`（工具关闭）。
    pub fn from_env_map(env: &HashMap<String, String>) -> Result<Option<Self>, ConfigError> {
        let base_url = env_string(env, &[ENV_IMAGE_BASE_URL]);
        let api_key = env_string(env, &[ENV_IMAGE_API_KEY]);
        let model = env_string(env, &[ENV_IMAGE_MODEL]);
        let size = env_string(env, &[ENV_IMAGE_SIZE]);
        if base_url.is_none() && api_key.is_none() && model.is_none() {
            if size.is_some() {
                return Err(ConfigError::InvalidEnv {
                    name: ENV_IMAGE_SIZE,
                    message: String::from(
                        "需同时设置 SEKAI_IMAGE_BASE_URL / SEKAI_IMAGE_API_KEY / SEKAI_IMAGE_MODEL",
                    ),
                });
            }
            return Ok(None);
        }
        let required = |value: Option<String>, name: &'static str| {
            value.ok_or(ConfigError::InvalidEnv {
                name,
                message: String::from(
                    "SEKAI_IMAGE_BASE_URL / SEKAI_IMAGE_API_KEY / SEKAI_IMAGE_MODEL 必须同时设置",
                ),
            })
        };
        let base_url = required(base_url, ENV_IMAGE_BASE_URL)?;
        let api_key = required(api_key, ENV_IMAGE_API_KEY)?;
        let model = required(model, ENV_IMAGE_MODEL)?;
        if !(base_url.starts_with("https://") || base_url.starts_with("http://"))
            || base_url.len() <= "https://".len()
            || base_url.chars().any(char::is_whitespace)
        {
            return Err(ConfigError::InvalidEnv {
                name: ENV_IMAGE_BASE_URL,
                message: format!("必须为 http(s):// 开头的 URL：{base_url}"),
            });
        }
        let base_url = base_url.trim_end_matches('/').to_string();
        if let Some(size) = &size
            && !valid_image_size(size)
        {
            return Err(ConfigError::InvalidEnv {
                name: ENV_IMAGE_SIZE,
                message: format!("必须为 WIDTHxHEIGHT（每边 64..=4096）：{size}"),
            });
        }
        Ok(Some(Self {
            base_url,
            api_key,
            model,
            size,
        }))
    }
}

/// 校验图像尺寸文本 `WIDTHxHEIGHT`（ASCII 十进制，每边 64..=4096）。
pub fn valid_image_size(value: &str) -> bool {
    let Some((width, height)) = value.split_once('x') else {
        return false;
    };
    let valid = |part: &str| {
        !part.is_empty()
            && part.len() <= 5
            && !part.starts_with('0')
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && part
                .parse::<u32>()
                .is_ok_and(|number| (64..=4096).contains(&number))
    };
    valid(width) && valid(height)
}

/// 解析逗号分隔 id 列表：trim、丢弃空项；值含 `*` 视为配置错误
/// （allowlist 是显式白名单，禁通配）。
fn parse_id_list(
    env: &HashMap<String, String>,
    name: &'static str,
) -> Result<Vec<String>, ConfigError> {
    let Some(raw) = env_string(env, &[name]) else {
        return Ok(Vec::new());
    };
    if raw.contains('*') {
        return Err(ConfigError::InvalidEnv {
            name,
            message: String::from("禁止通配符 *（allowlist 为显式 id 白名单）"),
        });
    }
    Ok(raw
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(String::from)
        .collect())
}

/// 解析命令行；先处理 --help/--version，再读环境与参数。
pub fn parse(args: &[String]) -> Result<Parsed, ConfigError> {
    if let Some(action) = early_action(args) {
        return Ok(action);
    }
    let mut config = Config::from_env()?;
    config.apply_args(args)?;
    Ok(Parsed::Run(Box::new(config)))
}

fn early_action(args: &[String]) -> Option<Parsed> {
    let mut flags = args.iter().map(String::as_str);
    let mut version = false;
    while let Some(flag) = flags.next() {
        match flag {
            "-h" | "--help" => return Some(Parsed::Help),
            "--version" => version = true,
            // Values (including valid Task names such as "--help") are not switches.
            "--goal" | "--goal-file" | "--link" | "--worker-bin" | "--worker-arg" | "--listen"
            | "--worker" | "--api" | "--model" | "--base-url" | "--max-steps" | "--ddl-ms"
            | "--timeout-ms" | "--wait-worker-ms" | "--trace" | "--allow-task"
            | "--prompt-addr" => {
                flags.next();
            }
            _ => {}
        }
    }
    version.then_some(Parsed::Version)
}

/// 版本字符串。
pub fn version_text() -> String {
    format!(
        "sekai-router {}",
        option_env!("CARGO_PKG_VERSION").unwrap_or("0.1.0")
    )
}

/// 用法帮助文本。
pub fn usage() -> String {
    format!(
        "sekai-router — Sekai Worker AI 控制端

用法：
  sekai-router --goal <TEXT> [选项]     批处理：执行一个目标后退出
  sekai-router [选项]                   交互会话（REPL）：无 --goal 时默认进入
  sekai-router --dry-run [选项]         只连接并列出Worker，不调用 LLM
  sekai-router --serve [选项]           无头 JSONL 服务模式：stdin 读请求、
                                        stdout 只写 JSONL（DSH 插件驱动；
                                        链路操作不调 LLM、无需 API key；
                                        prompt 方法需要 key）
                                        --prompt-addr 另开 prompt ingress
  sekai-router --feishu [选项]          飞书对话入口：WebSocket 长连接收事件、
                                        REST 回复原消息（需 SEKAI_FEISHU_APP_ID/
                                        _APP_SECRET；链路默认 tcp；prompt
                                        ingress 默认 off；详见
                                        docs/sekai-feishu.md）

必需环境变量：
  {ENV_LLM_API_KEY}    LLM API key（也接受提供方变量 DEEPSEEK_API_KEY / OPENAI_API_KEY /
                        ANTHROPIC_API_KEY 与历史 {ENV_API_KEY_ALT}；--dry-run、
                        交互会话与 --serve 的链路操作除外）
  {ENV_MQTT_ADDR}      MQTT broker 地址，例如 127.0.0.1:1883（--link mqtt 批处理时必需）

可选环境变量：
  {ENV_LLM_API}        接口形态：deepseek（默认，OpenAI 兼容 + DeepSeek 思考优化）/
                        openai（OpenAI 兼容 Chat Completions）/openai-responses/
                        anthropic（Anthropic Messages API）
  {ENV_LLM_BASE_URL}    通用 base URL（也接受 DEEPSEEK_BASE_URL / OPENAI_BASE_URL /
                        ANTHROPIC_BASE_URL 与历史 {ENV_BASE_URL_ALT}；缺省按接口：
                        deepseek={DEFAULT_BASE_URL}、openai/openai-responses=
                        https://api.openai.com/v1、anthropic=https://api.anthropic.com）
  {ENV_MODEL}           模型名（也接受 {ENV_LLM_MODEL}；缺省按接口取默认，
                        deepseek={DEFAULT_MODEL}）
  {ENV_REASONING_EFFORT}
                        思考/推理强度（minimal/low/medium/high/xhigh/max/ultra）：
                        deepseek 启用 thinking+reasoning_effort；openai 传
                        reasoning_effort；openai-responses 传 reasoning.effort；
                        anthropic 暂不发送扩展思考；缺省关闭 thinking
  {ENV_LINK}            链路类型 mqtt/stdio/tcp，默认 mqtt
  {ENV_WORKER_BIN}      stdio 链路拉起的 Worker 程序，默认 {DEFAULT_WORKER_BIN}
  {ENV_LISTEN_ADDR}     tcp 链路监听地址，默认 {DEFAULT_LISTEN_ADDR}
  {ENV_MQTT_USERNAME}   MQTT 用户名
  {ENV_MQTT_PASSWORD}   MQTT 密码
  {ENV_TOPIC_ROOT}      主题根，默认 {DEFAULT_TOPIC_ROOT}
  {ENV_TRACE}           trace JSONL 路径
  {ENV_PROMPT_ADDR}     prompt ingress 监听地址（HOST:PORT 或 off），默认按运行形态
  SEKAI_FEISHU_*        飞书入口配置（--feishu）：_APP_ID/_APP_SECRET 必需，
                        _DOMAIN/_ALLOW_USERS/_ALLOW_CHATS/_ACK/_MAX_STEPS/
                        _CONTEXT_TURNS/_IMAGE_INPUT 可选（docs/sekai-feishu.md §8）
  {ENV_FEISHU_IMAGE_INPUT}
                        读取用户发送/引用的飞书图片（on/off，默认 off；需视觉模型
                        与 im:resource 等权限，见 docs/sekai-feishu.md §4.6）
  SEKAI_IMAGE_*         飞书绘图工具（OpenAI 兼容 Images API）：_BASE_URL/
                        _API_KEY/_MODEL 需同时设置才启用；_SIZE 可选（WxH）
  {ENV_FEISHU_TASK_ADMINS}
                        允许 /task 管理的飞书 open_id（逗号分隔，另须通过普通 allowlist）
  {ENV_FEISHU_TASK_POLICY_FILE}
  {ENV_FEISHU_REMINDER_FILE}  飞书私聊提醒状态文件（可选，绝对路径）
                        动态 Task 授权的绝对文件路径（与 {ENV_FEISHU_TASK_ADMINS} 成对配置）
  {ENV_MAX_STEPS}        agent 最大步数（1..=64）；缺省按链路：直连 PC Worker
                        （stdio/tcp）不设上限，MQTT/嵌入式保留 {DEFAULT_MAX_STEPS}
  {ENV_CONTEXT_RETAIN_STEPS}
                        保留最近 N 轮工具结果原文（0..=16；0 = 关闭滚动压缩），
                        默认 {DEFAULT_CONTEXT_RETAIN_STEPS}
  {ENV_CONTEXT_BUDGET_BYTES}
                        上下文估算字节预算（{MIN_CONTEXT_BUDGET_BYTES}..={MAX_CONTEXT_BUDGET_BYTES}），
                        超过即结束本轮并以 context_budget 状态返回，默认 {DEFAULT_CONTEXT_BUDGET_BYTES}
  {ENV_DDL_MS} / {ENV_TIMEOUT_MS} / {ENV_WAIT_WORKER_MS} / {ENV_HTTP_TIMEOUT_MS}
                        执行预算 / 命令超时 / 等待上线 / HTTP 超时

选项：
  --goal <TEXT>         自然语言目标
  --goal-file <PATH>    从文件读取目标（UTF-8）
  --link <mqtt|stdio|tcp>
                        Worker 链路：mqtt=broker；stdio=拉起 sekai-worker 子进程；
                        tcp=监听端口等 sekai-worker connect 连入（默认 mqtt）
  --worker-bin <PATH>   stdio 链路的 Worker 程序（默认 {DEFAULT_WORKER_BIN}）
  --worker-arg <ARG>    追加到 Worker 的参数（可重复）
  --listen <HOST:PORT>  tcp 链路监听地址（默认 {DEFAULT_LISTEN_ADDR}）
  -i, --interactive     强制进入交互会话（与 --goal 互斥）
  --tui                 全屏 TUI 交互界面（蕴含 -i；非终端时回退行式 REPL）
  --worker <ID>         只允许操作指定Worker
  --api <NAME>          选择 LLM 接口形态：deepseek（默认）/openai/openai-responses/
                        anthropic（环境变量 {ENV_LLM_API}）
  --model <NAME>        覆盖模型
  --base-url <URL>      覆盖 API base URL
  --max-steps <N>       agent 最大步数（1..=64）；缺省直连 PC Worker（stdio/tcp）
                        不设上限、MQTT/嵌入式为 {DEFAULT_MAX_STEPS}
  --ddl-ms <N>          Worker端执行预算（默认 {DEFAULT_DDL_MS}；pc.exec 等长命令
                        建议显式传更大值，pc.ask 建议 60000，上限 300000）
  --timeout-ms <N>      控制端命令超时覆盖
  --wait-worker-ms <N>  等待Worker上线时间（默认 {DEFAULT_WAIT_WORKER_MS}）
  --allow-write         允许 gpio.config / gpio.write 等写操作
  --allow-tasks         允许下发Worker Task（含 pc.ask / pc.job 等长任务）
  --allow-task <NAME>   只允许指定 Task（可重复；与 --allow-tasks 互斥）
  --allow-admin         允许管理命令：serve admin/jump 与 sekai.set_time /
                        sekai.workers.set / sekai.cancel
  --prompt-addr <HOST:PORT|off>
                        prompt ingress 监听地址（Worker 经此把 prompt 交给
                        Router 调 LLM）；默认交互/--serve 模式
                        {DEFAULT_PROMPT_ADDR}、批处理模式 off；环境变量
                        {ENV_PROMPT_ADDR} 同义
  --json                stdout 输出单个 JSON 结果
  --dry-run             只连接链路并列出Worker，不调用 LLM
  --serve               无头 JSONL 服务模式（与 --goal/--goal-file/--tui/-i/--dry-run 互斥）
  --feishu              飞书对话入口：长连接事件泵 + REST 回复（docs/sekai-feishu.md；
                        与 --serve/--tui/-i/--goal/--goal-file/--dry-run 互斥，
                        链路未显式指定时默认 tcp）
  --trace <PATH>        写脱敏 JSONL trace
  -h, --help            显示本帮助
  --version             显示版本

交互会话（/link tcp 后，另一终端运行 sekai-worker connect <地址> 即可接入）：
  /help /link /workers /wait /policy /exit；非 / 开头输入即自然语言目标。

退出码：0 成功；2 配置错误；3 Worker不可用；4 LLM/API 错误；5 达到最大步数或上下文预算；6 Worker命令最终失败。
"
    )
}

fn validate_base_url(value: &str) -> Result<(), ConfigError> {
    if value.trim().is_empty() {
        return Err(ConfigError::InvalidArg(String::from("base URL 不能为空")));
    }
    if value.starts_with("http://") || value.starts_with("https://") {
        Ok(())
    } else {
        Err(ConfigError::InvalidArg(format!(
            "base URL 必须以 http:// 或 https:// 开头：{value}"
        )))
    }
}

/// 校验 prompt ingress 地址：`SocketAddr`（含 `[IPv6]:port`）或
/// `主机名:端口`（端口 0 放行，运行时展开为实际端口）。
fn validate_prompt_addr(value: &str) -> Result<(), ConfigError> {
    if value.parse::<std::net::SocketAddr>().is_ok() {
        return Ok(());
    }
    match value.rsplit_once(':') {
        Some((host, port)) => {
            if !host.is_empty() && !host.contains(':') && port.parse::<u16>().is_ok() {
                Ok(())
            } else {
                Err(invalid_prompt_addr(value))
            }
        }
        None => Err(invalid_prompt_addr(value)),
    }
}

fn invalid_prompt_addr(value: &str) -> ConfigError {
    ConfigError::InvalidArg(format!(
        "--prompt-addr/SEKAI_PROMPT_ADDR 非法：{value}（应为 HOST:PORT 或 off）"
    ))
}

fn parse_u64(name: &str, value: &str) -> Result<u64, ConfigError> {
    value
        .parse::<u64>()
        .map_err(|_| ConfigError::InvalidArg(format!("{name} 不是合法整数：{value}")))
}

fn env_string(env: &HashMap<String, String>, names: &[&str]) -> Option<String> {
    for name in names {
        if let Some(value) = env.get(*name) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(String::from(value));
            }
        }
    }
    None
}

fn env_u64(env: &HashMap<String, String>, name: &'static str) -> Result<Option<u64>, ConfigError> {
    match env.get(name) {
        Some(value) if !value.trim().is_empty() => {
            value
                .trim()
                .parse::<u64>()
                .map(Some)
                .map_err(|_| ConfigError::InvalidEnv {
                    name,
                    message: format!("不是合法整数：{value}"),
                })
        }
        _ => Ok(None),
    }
}

fn current_env() -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (key, value) in std::env::vars() {
        map.insert(key, value);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env() -> HashMap<String, String> {
        let mut map = HashMap::new();
        map.insert(String::from(ENV_MQTT_ADDR), String::from("127.0.0.1:1883"));
        map.insert(String::from(ENV_API_KEY), String::from("sk-test"));
        map
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| String::from(*item)).collect()
    }

    #[test]
    fn defaults_are_applied() {
        let config = Config::from_env_map(&env()).unwrap();
        assert_eq!(config.model, DEFAULT_MODEL);
        assert_eq!(config.reasoning_effort, None);
        assert_eq!(config.base_url, DEFAULT_BASE_URL);
        assert_eq!(config.max_steps, Some(DEFAULT_MAX_STEPS));
        assert_eq!(config.ddl_ms, DEFAULT_DDL_MS);
        assert_eq!(config.topic_root.as_str(), DEFAULT_TOPIC_ROOT);
        assert_eq!(config.link, LinkMode::Mqtt);
        assert_eq!(config.mqtt.as_ref().expect("mqtt 端点").port, 1883);
        assert_eq!(config.worker_bin, DEFAULT_WORKER_BIN);
        assert_eq!(config.listen_addr, DEFAULT_LISTEN_ADDR);
        assert!(!config.allow_write);
        assert!(!config.dry_run);
        assert!(!config.interactive);
    }

    #[test]
    fn context_policy_defaults_and_env_overrides() {
        let config = Config::from_env_map(&env()).unwrap();
        assert_eq!(config.context_policy(), ContextPolicy::default());
        assert_eq!(config.context_retain_steps, DEFAULT_CONTEXT_RETAIN_STEPS);
        assert_eq!(config.context_budget_bytes, DEFAULT_CONTEXT_BUDGET_BYTES);

        let mut map = env();
        map.insert(String::from(ENV_CONTEXT_RETAIN_STEPS), String::from("0"));
        map.insert(
            String::from(ENV_CONTEXT_BUDGET_BYTES),
            String::from("32768"),
        );
        let config = Config::from_env_map(&map).unwrap();
        assert_eq!(config.context_policy().retain_steps, 0);
        assert_eq!(config.context_policy().budget_bytes, 32_768);
    }

    #[test]
    fn context_env_values_are_validated() {
        for (name, value) in [
            (ENV_CONTEXT_RETAIN_STEPS, "17"),
            (ENV_CONTEXT_RETAIN_STEPS, "x"),
            (ENV_CONTEXT_BUDGET_BYTES, "1024"),
            (ENV_CONTEXT_BUDGET_BYTES, "1048577"),
            (ENV_CONTEXT_BUDGET_BYTES, "abc"),
        ] {
            let mut map = env();
            map.insert(String::from(name), String::from(value));
            assert!(
                matches!(
                    Config::from_env_map(&map).unwrap_err(),
                    ConfigError::InvalidEnv { name: actual, .. } if actual == name
                ),
                "{name}={value} 必须被拒绝"
            );
        }
    }

    #[test]
    fn max_steps_is_unlimited_for_direct_pc_worker_link() {
        // MQTT（非 PC Worker，嵌入式）：保留原上限 12。
        let config = Config::from_env_map(&env()).unwrap();
        assert_eq!(config.link, LinkMode::Mqtt);
        assert_eq!(config.max_steps, Some(DEFAULT_MAX_STEPS));

        // 直连 = PC Worker：不设上限（SEKAI_LINK 环境变量）。
        for link in ["stdio", "tcp"] {
            let mut map = env();
            map.insert(String::from(ENV_LINK), String::from(link));
            let config = Config::from_env_map(&map).unwrap();
            assert_eq!(config.max_steps, None, "SEKAI_LINK={link} 应不设上限");
        }

        // --link 是 CLI 覆写，同样生效（DSH 插件即 `--serve --link tcp`）。
        let mut config = Config::from_env_map(&env()).unwrap();
        config
            .apply_args(&args(&["--serve", "--link", "tcp"]))
            .unwrap();
        assert_eq!(config.link, LinkMode::Tcp);
        assert_eq!(config.max_steps, None);

        // --feishu 未显式指定链路时默认 tcp（PC Worker）：同样不设上限。
        let mut map = env();
        map.insert(String::from(ENV_FEISHU_APP_ID), String::from("cli_1"));
        map.insert(String::from(ENV_FEISHU_APP_SECRET), String::from("secret"));
        let mut config = Config::from_env_map(&map).unwrap();
        config.apply_args(&args(&["--feishu"])).unwrap();
        assert_eq!(config.link, LinkMode::Tcp);
        assert_eq!(config.max_steps, None);
    }

    #[test]
    fn explicit_max_steps_wins_over_link_default() {
        // 环境变量显式值：直连链路也按该值收敛。
        let mut map = env();
        map.insert(String::from(ENV_LINK), String::from("tcp"));
        map.insert(String::from(ENV_MAX_STEPS), String::from("7"));
        let mut config = Config::from_env_map(&map).unwrap();
        assert_eq!(config.max_steps, Some(7));

        // CLI 显式值优先于环境变量。
        config
            .apply_args(&args(&["--serve", "--max-steps", "9"]))
            .unwrap();
        assert_eq!(config.max_steps, Some(9));

        // 显式值 + 随后使用 --link 改写链路：显式值保持不变。
        let mut config = Config::from_env_map(&env()).unwrap();
        config
            .apply_args(&args(&["--serve", "--max-steps", "5", "--link", "tcp"]))
            .unwrap();
        assert_eq!(config.max_steps, Some(5));

        // MQTT 链路上的显式值同样生效（不因链路丢弃）。
        let mut config = Config::from_env_map(&env()).unwrap();
        config
            .apply_args(&args(&["--serve", "--max-steps", "3", "--link", "mqtt"]))
            .unwrap();
        assert_eq!(config.max_steps, Some(3));
    }

    #[test]
    fn llm_api_env_selects_protocol_and_defaults() {
        let mut map = env();
        map.insert(String::from(ENV_LLM_API), String::from("anthropic"));
        map.insert(String::from(ENV_ANTHROPIC_API_KEY), String::from("sk-ant"));
        map.insert(
            String::from(ENV_ANTHROPIC_BASE_URL),
            String::from("https://anthropic.example/"),
        );
        let config = Config::from_env_map(&map).unwrap();
        assert_eq!(config.api, LlmApi::Anthropic);
        assert_eq!(config.api_key.as_deref(), Some("sk-ant"));
        assert_eq!(config.base_url, "https://anthropic.example/");
        assert_eq!(config.model, LlmApi::Anthropic.default_model());

        // 通用变量优先于提供方专用变量；模型别名 SEKAI_LLM_MODEL 生效。
        let mut map = env();
        map.remove(ENV_API_KEY);
        map.insert(String::from(ENV_LLM_API), String::from("openai-responses"));
        map.insert(String::from(ENV_LLM_API_KEY), String::from("sk-generic"));
        map.insert(String::from(ENV_OPENAI_API_KEY), String::from("sk-openai"));
        map.insert(
            String::from(ENV_LLM_BASE_URL),
            String::from("http://127.0.0.1:9/v1"),
        );
        map.insert(String::from(ENV_LLM_MODEL), String::from("custom-model"));
        let config = Config::from_env_map(&map).unwrap();
        assert_eq!(config.api, LlmApi::OpenAiResponses);
        assert_eq!(config.api_key.as_deref(), Some("sk-generic"));
        assert_eq!(config.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(config.model, "custom-model");

        // 显式枚举值非法时报配置错误。
        let mut map = env();
        map.insert(String::from(ENV_LLM_API), String::from("unknown"));
        assert!(matches!(
            Config::from_env_map(&map).unwrap_err(),
            ConfigError::InvalidEnv {
                name: ENV_LLM_API,
                ..
            }
        ));
    }

    #[test]
    fn llm_provider_inferred_from_provider_env_and_generic_base_url() {
        // 只有 Anthropic 变量：推断 Anthropic 并使用其默认 base/model。
        let mut map = HashMap::new();
        map.insert(String::from(ENV_MQTT_ADDR), String::from("127.0.0.1:1883"));
        map.insert(String::from(ENV_ANTHROPIC_API_KEY), String::from("sk-ant"));
        let config = Config::from_env_map(&map).unwrap();
        assert_eq!(config.api, LlmApi::Anthropic);
        assert_eq!(config.base_url, LlmApi::Anthropic.default_base_url());
        assert_eq!(config.model, LlmApi::Anthropic.default_model());

        // 只有 OpenAI 变量：推断通用 OpenAI 兼容接口。
        map.remove(ENV_ANTHROPIC_API_KEY);
        map.insert(String::from(ENV_OPENAI_API_KEY), String::from("sk-oa"));
        let config = Config::from_env_map(&map).unwrap();
        assert_eq!(config.api, LlmApi::OpenAi);
        assert_eq!(config.base_url, LlmApi::OpenAi.default_base_url());
        assert_eq!(config.api_key.as_deref(), Some("sk-oa"));

        // 只有通用变量：非 DeepSeek/Anthropic 的 base URL 按通用 OpenAI 兼容处理。
        map.remove(ENV_OPENAI_API_KEY);
        map.insert(String::from(ENV_LLM_API_KEY), String::from("sk-generic"));
        map.insert(
            String::from(ENV_LLM_BASE_URL),
            String::from("http://127.0.0.1:11434/v1"),
        );
        let config = Config::from_env_map(&map).unwrap();
        assert_eq!(config.api, LlmApi::OpenAi);
        assert_eq!(config.base_url, "http://127.0.0.1:11434/v1");

        // 通用 base URL 指向 DeepSeek：仍可推断回 DeepSeek 优化模式。
        map.insert(
            String::from(ENV_LLM_BASE_URL),
            String::from("https://api.deepseek.com"),
        );
        let config = Config::from_env_map(&map).unwrap();
        assert_eq!(config.api, LlmApi::DeepSeek);
    }

    #[test]
    fn api_cli_flag_switches_protocol_and_reselects_credentials() {
        let mut map = env();
        map.insert(String::from(ENV_ANTHROPIC_API_KEY), String::from("sk-ant"));
        let mut config = Config::from_env_map(&map).unwrap();
        assert_eq!(config.api, LlmApi::DeepSeek);
        assert_eq!(config.api_key.as_deref(), Some("sk-test"));
        config.apply_args(&args(&["--api", "anthropic"])).unwrap();
        assert_eq!(config.api, LlmApi::Anthropic);
        assert_eq!(config.api_key.as_deref(), Some("sk-ant"));
        assert_eq!(config.base_url, LlmApi::Anthropic.default_base_url());
        assert_eq!(config.model, LlmApi::Anthropic.default_model());

        // 只有不匹配的提供方 key：切换接口后不得沿用旧提供方 key。
        let mut map = env();
        map.remove(ENV_API_KEY);
        map.insert(String::from(ENV_OPENAI_API_KEY), String::from("sk-openai"));
        let mut config = Config::from_env_map(&map).unwrap();
        config.apply_args(&args(&["--api", "anthropic"])).unwrap();
        assert_eq!(config.api, LlmApi::Anthropic);
        assert_eq!(config.api_key, None);

        // --api 不改写显式 --model/--base-url（任意顺序）。
        let mut config = Config::from_env_map(&env()).unwrap();
        config
            .apply_args(&args(&[
                "--base-url",
                "http://127.0.0.1:8080/v1",
                "--api",
                "openai",
                "--model",
                "local-model",
            ]))
            .unwrap();
        assert_eq!(config.api, LlmApi::OpenAi);
        assert_eq!(config.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(config.model, "local-model");

        let mut config = Config::from_env_map(&env()).unwrap();
        config
            .apply_args(&args(&[
                "--api",
                "anthropic",
                "--base-url",
                "https://x.example",
            ]))
            .unwrap();
        assert_eq!(config.base_url, "https://x.example");

        let mut config = Config::from_env_map(&env()).unwrap();
        assert!(config.apply_args(&args(&["--api", "bogus"])).is_err());
    }

    #[test]
    fn reasoning_effort_env_is_validated_and_normalized() {
        let mut map = env();
        assert_eq!(Config::from_env_map(&map).unwrap().reasoning_effort, None);

        map.insert(String::from(ENV_REASONING_EFFORT), String::from(" High "));
        assert_eq!(
            Config::from_env_map(&map)
                .unwrap()
                .reasoning_effort
                .as_deref(),
            Some("high")
        );

        map.insert(String::from(ENV_REASONING_EFFORT), String::new());
        assert_eq!(Config::from_env_map(&map).unwrap().reasoning_effort, None);

        map.insert(String::from(ENV_REASONING_EFFORT), String::from("turbo"));
        assert!(matches!(
            Config::from_env_map(&map).unwrap_err(),
            ConfigError::InvalidEnv {
                name: ENV_REASONING_EFFORT,
                ..
            }
        ));
    }

    #[test]
    fn missing_mqtt_is_an_error_only_for_mqtt_batch() {
        let mut map = env();
        map.remove(ENV_MQTT_ADDR);
        // mqtt 批处理（含 dry-run）：仍要求 SEKAI_MQTT_ADDR。
        let mut config = Config::from_env_map(&map).unwrap();
        assert_eq!(
            config.apply_args(&args(&["--goal", "x"])).unwrap_err(),
            ConfigError::MissingEnv(ENV_MQTT_ADDR)
        );
        let mut config = Config::from_env_map(&map).unwrap();
        assert_eq!(
            config.apply_args(&args(&["--dry-run"])).unwrap_err(),
            ConfigError::MissingEnv(ENV_MQTT_ADDR)
        );
        // 直连链路：不需要 broker 地址。
        let mut config = Config::from_env_map(&map).unwrap();
        config
            .apply_args(&args(&["--link", "tcp", "--dry-run"]))
            .unwrap();
        assert_eq!(config.link, LinkMode::Tcp);
        // 交互模式：也不强制。
        let mut config = Config::from_env_map(&map).unwrap();
        config.apply_args(&args(&[])).unwrap();
        assert!(config.interactive);
    }

    #[test]
    fn link_and_direct_flags_are_parsed() {
        let mut config = Config::from_env_map(&env()).unwrap();
        config
            .apply_args(&args(&[
                "--link",
                "stdio",
                "--worker-bin",
                "./sekai-worker",
                "--worker-arg",
                "--family=stm32f1",
                "--worker-arg",
                "--boot-id",
                "--listen",
                "0.0.0.0:9000",
                "--dry-run",
            ]))
            .unwrap();
        assert_eq!(config.link, LinkMode::Stdio);
        assert_eq!(config.worker_bin, "./sekai-worker");
        assert_eq!(
            config.worker_args,
            vec![String::from("--family=stm32f1"), String::from("--boot-id")]
        );
        assert_eq!(config.listen_addr, "0.0.0.0:9000");

        // 非法取值。
        let mut config = Config::from_env_map(&env()).unwrap();
        assert!(
            config
                .apply_args(&args(&["--link", "grpc", "--dry-run"]))
                .is_err()
        );
        let mut config = Config::from_env_map(&env()).unwrap();
        assert!(
            config
                .apply_args(&args(&["--listen", "bad addr", "--dry-run"]))
                .is_err()
        );
        let mut config = Config::from_env_map(&env()).unwrap();
        assert!(
            config
                .apply_args(&args(&["--worker-bin", " ", "--dry-run"]))
                .is_err()
        );
    }

    #[test]
    fn interactive_mode_semantics() {
        // 无 goal 且非 dry-run：自动进入交互模式。
        let mut config = Config::from_env_map(&env()).unwrap();
        config.apply_args(&args(&["--link", "tcp"])).unwrap();
        assert!(config.interactive);
        assert!(config.goal.is_none());
        // 显式 -i 同样进入，且可无 API key。
        let mut map = env();
        map.remove(ENV_API_KEY);
        let mut config = Config::from_env_map(&map).unwrap();
        config.apply_args(&args(&["--link", "tcp", "-i"])).unwrap();
        assert!(config.interactive);
        // -i 与 --goal 冲突。
        let mut config = Config::from_env_map(&env()).unwrap();
        assert!(config.apply_args(&args(&["-i", "--goal", "x"])).is_err());
    }

    #[test]
    fn tui_flag_implies_interactive() {
        // --tui 蕴含 interactive，且可无 API key（与 -i 同语义）。
        let mut map = env();
        map.remove(ENV_API_KEY);
        let mut config = Config::from_env_map(&map).unwrap();
        config
            .apply_args(&args(&["--link", "tcp", "--tui"]))
            .unwrap();
        assert!(config.tui);
        assert!(config.interactive);
        // 默认不启用。
        let mut config = Config::from_env_map(&env()).unwrap();
        config.apply_args(&args(&["--link", "tcp"])).unwrap();
        assert!(!config.tui);
        // --tui 与 --goal 冲突。
        let mut config = Config::from_env_map(&env()).unwrap();
        assert!(config.apply_args(&args(&["--tui", "--goal", "x"])).is_err());
    }

    #[test]
    fn serve_mode_semantics() {
        // --serve：无 goal 合法、不进交互、不需要 API key 与 MQTT 地址。
        let mut map = env();
        map.remove(ENV_API_KEY);
        map.remove(ENV_MQTT_ADDR);
        let mut config = Config::from_env_map(&map).unwrap();
        config.apply_args(&args(&["--serve"])).unwrap();
        assert!(config.serve);
        assert!(!config.interactive);
        assert!(config.goal.is_none());
        assert!(!config.dry_run);
        // 链路默认值照常可配（serve 的 link 请求会用到）。
        let mut config = Config::from_env_map(&map).unwrap();
        config
            .apply_args(&args(&[
                "--serve",
                "--listen",
                "127.0.0.1:7500",
                "--worker",
                "host-gpio",
            ]))
            .unwrap();
        assert_eq!(config.listen_addr, "127.0.0.1:7500");
        assert_eq!(config.worker_filter.as_deref(), Some("host-gpio"));
    }

    #[test]
    fn serve_conflicts_with_other_frontend_flags() {
        for bad in [
            vec!["--serve", "--goal", "x"],
            vec!["--serve", "--dry-run"],
            vec!["--serve", "-i"],
            vec!["--serve", "--tui"],
        ] {
            let mut config = Config::from_env_map(&env()).unwrap();
            let error = config.apply_args(&args(&bad)).unwrap_err();
            assert!(
                matches!(error, ConfigError::Conflict(ref text) if text.contains("--serve")),
                "{bad:?} 应报 --serve 冲突，得到 {error:?}"
            );
        }
        // --goal-file 同样冲突（冲突在文件读取前判定）。
        let mut config = Config::from_env_map(&env()).unwrap();
        assert!(
            config
                .apply_args(&args(&["--serve", "--goal-file", "no-such-file.txt"]))
                .is_err()
        );
    }

    fn feishu_env() -> HashMap<String, String> {
        let mut map = env();
        map.insert(String::from(ENV_FEISHU_APP_ID), String::from("cli_test"));
        map.insert(
            String::from(ENV_FEISHU_APP_SECRET),
            String::from("secret-value"),
        );
        map
    }

    #[test]
    fn feishu_flag_conflicts_with_other_frontends() {
        for bad in [
            vec!["--feishu", "--serve"],
            vec!["--feishu", "--goal", "x"],
            vec!["--feishu", "--goal-file", "no-such-file.txt"],
            vec!["--feishu", "--dry-run"],
            vec!["--feishu", "-i"],
            vec!["--feishu", "--tui"],
        ] {
            let mut config = Config::from_env_map(&feishu_env()).unwrap();
            let error = config.apply_args(&args(&bad)).unwrap_err();
            assert!(
                matches!(error, ConfigError::Conflict(ref text) if text.contains("--feishu")),
                "{bad:?} 应报 --feishu 冲突，得到 {error:?}"
            );
        }
    }

    #[test]
    fn feishu_requires_credentials_and_defaults_link_tcp() {
        // 缺凭据：MissingEnv，退出码 2。
        let mut config = Config::from_env_map(&env()).unwrap();
        let error = config.apply_args(&args(&["--feishu"])).unwrap_err();
        assert_eq!(error, ConfigError::MissingEnv(ENV_FEISHU_APP_ID));
        assert_eq!(error.exit_code(), 2);

        let mut map = feishu_env();
        map.remove(ENV_FEISHU_APP_SECRET);
        let mut config = Config::from_env_map(&map).unwrap();
        assert_eq!(
            config.apply_args(&args(&["--feishu"])).unwrap_err(),
            ConfigError::MissingEnv(ENV_FEISHU_APP_SECRET)
        );

        // 凭据齐全：默认链路 tcp、prompt ingress off、非交互、无 goal。
        let mut config = Config::from_env_map(&feishu_env()).unwrap();
        config.apply_args(&args(&["--feishu"])).unwrap();
        assert!(config.feishu);
        assert_eq!(config.link, LinkMode::Tcp);
        assert_eq!(config.prompt_addr, None);
        assert!(!config.interactive);
        assert!(!config.serve);

        // 无 API key 也可启动（运行期按 llm_unavailable 回复，见
        // docs/sekai-feishu.md §5.2）。
        let mut map = feishu_env();
        map.remove(ENV_API_KEY);
        let mut config = Config::from_env_map(&map).unwrap();
        config.apply_args(&args(&["--feishu"])).unwrap();
    }

    #[test]
    fn feishu_link_default_respects_explicit_link() {
        // SEKAI_LINK 显式指定：保持用户选择，不覆盖为 tcp。
        let mut map = feishu_env();
        map.insert(String::from(ENV_LINK), String::from("stdio"));
        let mut config = Config::from_env_map(&map).unwrap();
        config.apply_args(&args(&["--feishu"])).unwrap();
        assert_eq!(config.link, LinkMode::Stdio);
        // --link 显式指定：同样保持。
        let mut config = Config::from_env_map(&feishu_env()).unwrap();
        config
            .apply_args(&args(&["--feishu", "--link", "mqtt"]))
            .unwrap();
        assert_eq!(config.link, LinkMode::Mqtt);
    }

    #[test]
    fn feishu_env_structural_validation() {
        let mut map = feishu_env();
        map.insert(
            String::from(ENV_FEISHU_DOMAIN),
            String::from("http://open.feishu.cn"),
        );
        assert!(matches!(
            Config::from_env_map(&map),
            Err(ConfigError::InvalidEnv {
                name: ENV_FEISHU_DOMAIN,
                ..
            })
        ));

        let mut map = feishu_env();
        map.insert(
            String::from(ENV_FEISHU_ALLOW_USERS),
            String::from("ou_a,*,ou_b"),
        );
        assert!(matches!(
            Config::from_env_map(&map),
            Err(ConfigError::InvalidEnv {
                name: ENV_FEISHU_ALLOW_USERS,
                ..
            })
        ));

        let mut map = feishu_env();
        map.insert(String::from(ENV_FEISHU_ACK), String::from("maybe"));
        assert!(matches!(
            Config::from_env_map(&map),
            Err(ConfigError::InvalidEnv {
                name: ENV_FEISHU_ACK,
                ..
            })
        ));

        let mut map = feishu_env();
        map.insert(String::from(ENV_FEISHU_MAX_STEPS), String::from("33"));
        assert!(matches!(
            Config::from_env_map(&map),
            Err(ConfigError::InvalidEnv {
                name: ENV_FEISHU_MAX_STEPS,
                ..
            })
        ));

        for bad in ["51", "not-a-number"] {
            let mut map = feishu_env();
            map.insert(String::from(ENV_FEISHU_CONTEXT_TURNS), String::from(bad));
            assert!(
                matches!(
                    Config::from_env_map(&map),
                    Err(ConfigError::InvalidEnv {
                        name: ENV_FEISHU_CONTEXT_TURNS,
                        ..
                    })
                ),
                "SEKAI_FEISHU_CONTEXT_TURNS={bad} 应报配置错误"
            );
        }
    }

    #[test]
    fn feishu_task_admin_requires_paired_explicit_config() {
        let mut vars = feishu_env();
        assert!(
            FeishuTaskAdminConfig::from_env_map(&vars)
                .unwrap()
                .is_none()
        );
        let path = std::env::temp_dir().join("sekai-task-policy.json");
        vars.insert(
            ENV_FEISHU_TASK_POLICY_FILE.into(),
            path.display().to_string(),
        );
        assert!(FeishuTaskAdminConfig::from_env_map(&vars).is_err());
        for invalid in ["*", "oc_chat", "ou_", "ou_abc.*", "u_user"] {
            vars.insert(ENV_FEISHU_TASK_ADMINS.into(), invalid.into());
            assert!(FeishuTaskAdminConfig::from_env_map(&vars).is_err());
        }
        vars.insert(ENV_FEISHU_TASK_ADMINS.into(), "ou_b, ou_a, ou_b".into());
        let admin = FeishuTaskAdminConfig::from_env_map(&vars).unwrap().unwrap();
        assert_eq!(admin.open_ids, ["ou_a", "ou_b"]);
        assert_eq!(admin.policy_file, path);
        vars.insert(ENV_FEISHU_TASK_POLICY_FILE.into(), "relative.json".into());
        assert!(FeishuTaskAdminConfig::from_env_map(&vars).is_err());
        vars.remove(ENV_FEISHU_TASK_POLICY_FILE);
        assert!(FeishuTaskAdminConfig::from_env_map(&vars).is_err());
    }

    #[test]
    fn feishu_lists_trim_and_drop_empty() {
        let mut map = feishu_env();
        map.insert(
            String::from(ENV_FEISHU_ALLOW_CHATS),
            String::from(" oc_1 , oc_2 ,, oc_3,"),
        );
        map.insert(String::from(ENV_FEISHU_ALLOW_USERS), String::from("ou_x"));
        map.insert(String::from(ENV_FEISHU_MAX_STEPS), String::from("8"));
        map.insert(String::from(ENV_FEISHU_CONTEXT_TURNS), String::from("3"));
        map.insert(String::from(ENV_FEISHU_ACK), String::from("off"));
        map.insert(String::from(ENV_FEISHU_IMAGE_INPUT), String::from("on"));
        let config = Config::from_env_map(&map).unwrap();
        assert_eq!(
            config.feishu_config.allow_chats,
            vec!["oc_1", "oc_2", "oc_3"]
        );
        assert_eq!(config.feishu_config.allow_users, vec!["ou_x"]);
        assert!(!config.feishu_config.ack);
        assert!(config.feishu_config.image_input);
        assert_eq!(config.feishu_config.max_steps, Some(8));
        assert_eq!(config.feishu_config.context_turns, 3);
        assert_eq!(config.feishu_config.domain, DEFAULT_FEISHU_DOMAIN);
    }

    #[test]
    fn feishu_image_input_defaults_off_and_validates() {
        let config = Config::from_env_map(&feishu_env()).unwrap();
        assert!(!config.feishu_config.image_input);

        let mut map = feishu_env();
        map.insert(String::from(ENV_FEISHU_IMAGE_INPUT), String::from("ON"));
        assert!(
            Config::from_env_map(&map)
                .unwrap()
                .feishu_config
                .image_input
        );

        map.insert(String::from(ENV_FEISHU_IMAGE_INPUT), String::from("off"));
        assert!(
            !Config::from_env_map(&map)
                .unwrap()
                .feishu_config
                .image_input
        );

        map.insert(String::from(ENV_FEISHU_IMAGE_INPUT), String::from("maybe"));
        assert!(matches!(
            Config::from_env_map(&map),
            Err(ConfigError::InvalidEnv {
                name: ENV_FEISHU_IMAGE_INPUT,
                ..
            })
        ));
    }

    #[test]
    fn feishu_context_turns_defaults_and_disables() {
        let config = Config::from_env_map(&feishu_env()).unwrap();
        assert_eq!(
            config.feishu_config.context_turns,
            DEFAULT_FEISHU_CONTEXT_TURNS
        );

        let mut map = feishu_env();
        map.insert(String::from(ENV_FEISHU_CONTEXT_TURNS), String::from("0"));
        let config = Config::from_env_map(&map).unwrap();
        assert_eq!(config.feishu_config.context_turns, 0);
    }

    #[test]
    fn image_config_absent_disables_and_partial_is_rejected() {
        let config = Config::from_env_map(&feishu_env()).unwrap();
        assert!(config.image.is_none());

        let mut map = feishu_env();
        map.insert(String::from(ENV_IMAGE_SIZE), String::from("1024x1024"));
        assert!(matches!(
            Config::from_env_map(&map),
            Err(ConfigError::InvalidEnv {
                name: ENV_IMAGE_SIZE,
                ..
            })
        ));

        for present in [
            (ENV_IMAGE_BASE_URL, "https://img.example"),
            (ENV_IMAGE_API_KEY, "img-key"),
            (ENV_IMAGE_MODEL, "image-model"),
        ] {
            let mut map = feishu_env();
            map.insert(String::from(present.0), String::from(present.1));
            assert!(
                matches!(
                    Config::from_env_map(&map),
                    Err(ConfigError::InvalidEnv { .. })
                ),
                "仅设置 {} 应报配置错误",
                present.0
            );
        }
    }

    #[test]
    fn image_config_parses_and_redacts_key() {
        let mut map = feishu_env();
        map.insert(
            String::from(ENV_IMAGE_BASE_URL),
            String::from("http://127.0.0.1:9000/"),
        );
        map.insert(
            String::from(ENV_IMAGE_API_KEY),
            String::from("image-secret"),
        );
        map.insert(String::from(ENV_IMAGE_MODEL), String::from("img-model"));
        map.insert(String::from(ENV_IMAGE_SIZE), String::from("1024x1024"));
        let config = Config::from_env_map(&map).unwrap();
        let image = config.image.as_ref().expect("image config");
        assert_eq!(image.base_url, "http://127.0.0.1:9000");
        assert_eq!(image.model, "img-model");
        assert_eq!(image.size.as_deref(), Some("1024x1024"));
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("image-secret"), "{rendered}");
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn image_config_rejects_invalid_values() {
        let base = |url: &str, size: Option<&str>| {
            let mut map = feishu_env();
            map.insert(String::from(ENV_IMAGE_BASE_URL), String::from(url));
            map.insert(String::from(ENV_IMAGE_API_KEY), String::from("k"));
            map.insert(String::from(ENV_IMAGE_MODEL), String::from("m"));
            if let Some(size) = size {
                map.insert(String::from(ENV_IMAGE_SIZE), String::from(size));
            }
            map
        };
        for url in ["ftp://x", "https://", "http://bad url"] {
            assert!(
                Config::from_env_map(&base(url, None)).is_err(),
                "bad url {url}"
            );
        }
        for size in [
            "1024",
            "1024X1024",
            "0x1024",
            "063x1024",
            "10x10",
            "4096x4097",
            "5000x5000",
            "1024x",
        ] {
            assert!(
                Config::from_env_map(&base("https://img.example", Some(size))).is_err(),
                "bad size {size}"
            );
        }
        for size in ["64x64", "1024x1024", "1536x1024"] {
            assert!(
                Config::from_env_map(&base("https://img.example", Some(size))).is_ok(),
                "valid size {size}"
            );
        }
    }

    #[test]
    fn feishu_debug_redacts_secret() {
        let config = Config::from_env_map(&feishu_env()).unwrap();
        let text = format!("{config:?}");
        assert!(
            !text.contains("secret-value"),
            "Debug 不得泄漏 app_secret：{text}"
        );
        assert!(text.contains("<redacted>"));
    }

    #[test]
    fn prompt_addr_defaults_by_frontend_mode() {
        // 批处理（--goal）：默认 off（进程短命）。
        let mut config = Config::from_env_map(&env()).unwrap();
        config.apply_args(&args(&["--goal", "x"])).unwrap();
        assert_eq!(config.prompt_addr, None);
        // dry-run（批处理形态）：同样 off。
        let mut config = Config::from_env_map(&env()).unwrap();
        config.apply_args(&args(&["--dry-run"])).unwrap();
        assert_eq!(config.prompt_addr, None);
        // 交互（默认 / -i / --tui）：默认 127.0.0.1:7422。
        let mut config = Config::from_env_map(&env()).unwrap();
        config.apply_args(&args(&[])).unwrap();
        assert_eq!(
            config.prompt_addr.as_deref(),
            Some(DEFAULT_PROMPT_ADDR),
            "交互模式应默认开启 prompt 通道"
        );
        let mut config = Config::from_env_map(&env()).unwrap();
        config.apply_args(&args(&["-i"])).unwrap();
        assert_eq!(config.prompt_addr.as_deref(), Some(DEFAULT_PROMPT_ADDR));
        let mut config = Config::from_env_map(&env()).unwrap();
        config.apply_args(&args(&["--tui"])).unwrap();
        assert_eq!(config.prompt_addr.as_deref(), Some(DEFAULT_PROMPT_ADDR));
        // serve：同样默认开启。
        let mut config = Config::from_env_map(&env()).unwrap();
        config.apply_args(&args(&["--serve"])).unwrap();
        assert_eq!(config.prompt_addr.as_deref(), Some(DEFAULT_PROMPT_ADDR));
    }

    #[test]
    fn prompt_addr_cli_and_env_override() {
        // CLI 显式地址。
        let mut config = Config::from_env_map(&env()).unwrap();
        config
            .apply_args(&args(&["--prompt-addr", "127.0.0.1:7500"]))
            .unwrap();
        assert_eq!(config.prompt_addr.as_deref(), Some("127.0.0.1:7500"));
        // 批处理模式也可显式开启。
        let mut config = Config::from_env_map(&env()).unwrap();
        config
            .apply_args(&args(&["--goal", "x", "--prompt-addr", "0.0.0.0:7422"]))
            .unwrap();
        assert_eq!(config.prompt_addr.as_deref(), Some("0.0.0.0:7422"));
        // off 显式关闭（覆盖默认）。
        let mut config = Config::from_env_map(&env()).unwrap();
        config.apply_args(&args(&["--prompt-addr", "off"])).unwrap();
        assert_eq!(config.prompt_addr, None);
        // 环境变量：地址与 off。
        let mut map = env();
        map.insert(
            String::from(ENV_PROMPT_ADDR),
            String::from("127.0.0.1:7501"),
        );
        let mut config = Config::from_env_map(&map).unwrap();
        config.apply_args(&args(&[])).unwrap();
        assert_eq!(config.prompt_addr.as_deref(), Some("127.0.0.1:7501"));
        let mut map = env();
        map.insert(String::from(ENV_PROMPT_ADDR), String::from("off"));
        let mut config = Config::from_env_map(&map).unwrap();
        config.apply_args(&args(&[])).unwrap();
        assert_eq!(config.prompt_addr, None);
        // CLI 覆盖环境变量。
        let mut map = env();
        map.insert(
            String::from(ENV_PROMPT_ADDR),
            String::from("127.0.0.1:7501"),
        );
        let mut config = Config::from_env_map(&map).unwrap();
        config.apply_args(&args(&["--prompt-addr", "off"])).unwrap();
        assert_eq!(config.prompt_addr, None);
    }

    #[test]
    fn prompt_addr_invalid_values_are_rejected() {
        for bad in ["127.0.0.1", "host:99999", "abc", ":7422"] {
            let mut config = Config::from_env_map(&env()).unwrap();
            let error = config
                .apply_args(&args(&["--prompt-addr", bad]))
                .unwrap_err();
            assert!(
                matches!(error, ConfigError::InvalidArg(ref text) if text.contains(bad)),
                "{bad} 应报非法地址，得到 {error:?}"
            );
        }
        // 主机名:端口 与 [IPv6]:端口 放行；端口 0 放行（运行时展开）。
        for good in ["localhost:7422", "[::1]:7422", "127.0.0.1:0"] {
            let mut config = Config::from_env_map(&env()).unwrap();
            config.apply_args(&args(&["--prompt-addr", good])).unwrap();
            assert_eq!(config.prompt_addr.as_deref(), Some(good));
        }
    }

    #[test]
    fn help_switches_can_be_exact_task_names() {
        let argv = args(&[
            "--serve",
            "--allow-task",
            "--help",
            "--allow-task",
            "--version",
        ]);
        assert!(early_action(&argv).is_none());
        let mut config = Config::from_env_map(&env()).unwrap();
        config.apply_args(&argv).unwrap();
        assert_eq!(config.allowed_tasks, ["--help", "--version"]);
        assert!(matches!(
            early_action(&args(&["--allow-task", "echo", "--help"])),
            Some(Parsed::Help)
        ));
    }

    #[test]
    fn allow_task_flag_collects_and_validates_names() {
        let mut config = Config::from_env_map(&env()).unwrap();
        config
            .apply_args(&args(&[
                "--goal",
                "run echo",
                "--allow-task",
                "echo",
                "--allow-task",
                " pc.ask ",
                "--allow-task",
                "echo",
            ]))
            .unwrap();
        assert_eq!(
            config.allowed_tasks,
            vec![String::from("echo"), String::from("pc.ask")]
        );
        assert!(!config.allow_tasks);

        // 通配符与非法名称报配置错误。
        for bad in ["*", "ECHO", "bad name"] {
            let mut config = Config::from_env_map(&env()).unwrap();
            assert!(
                config
                    .apply_args(&args(&["--goal", "x", "--allow-task", bad]))
                    .is_err(),
                "should reject {bad:?}"
            );
        }
        // 全开与精确授权互斥（两种顺序都拦）。
        for argv in [
            vec!["--goal", "x", "--allow-tasks", "--allow-task", "echo"],
            vec!["--goal", "x", "--allow-task", "echo", "--allow-tasks"],
        ] {
            let mut config = Config::from_env_map(&env()).unwrap();
            assert!(config.apply_args(&args(&argv)).is_err(), "{argv:?}");
        }
    }

    #[test]
    fn cli_overrides_and_policy_flags() {
        let mut config = Config::from_env_map(&env()).unwrap();
        config
            .apply_args(&args(&[
                "--goal",
                "read IO4",
                "--worker",
                "host-gpio",
                "--model",
                "deepseek-v4-pro",
                "--max-steps",
                "3",
                "--ddl-ms",
                "2000",
                "--timeout-ms",
                "30000",
                "--allow-write",
                "--allow-tasks",
                "--allow-admin",
                "--json",
                "--trace",
                "trace.jsonl",
            ]))
            .unwrap();
        assert_eq!(config.goal.as_deref(), Some("read IO4"));
        assert_eq!(config.worker_filter.as_deref(), Some("host-gpio"));
        assert_eq!(config.model, "deepseek-v4-pro");
        assert_eq!(config.max_steps, Some(3));
        assert_eq!(config.ddl_ms, 2000);
        assert_eq!(config.timeout_ms, Some(30_000));
        assert!(config.allow_write && config.allow_tasks && config.allow_admin);
        assert!(config.json);
        assert_eq!(
            config.trace_path.as_deref(),
            Some(std::path::Path::new("trace.jsonl"))
        );
    }

    #[test]
    fn goal_required_unless_dry_run_or_interactive() {
        // dry-run：无 goal 合法。
        let mut config = Config::from_env_map(&env()).unwrap();
        config.apply_args(&args(&["--dry-run"])).unwrap();
        assert!(config.dry_run);
        assert!(config.goal.is_none());
        assert!(!config.interactive);
    }

    #[test]
    fn api_key_required_unless_dry_run() {
        let mut map = env();
        map.remove(ENV_API_KEY);
        let mut config = Config::from_env_map(&map).unwrap();
        assert_eq!(
            config.apply_args(&args(&["--goal", "hi"])).unwrap_err(),
            ConfigError::ApiKeyRequired
        );
        let mut config = Config::from_env_map(&map).unwrap();
        config.apply_args(&args(&["--dry-run"])).unwrap();
    }

    #[test]
    fn api_key_can_come_from_alt_var() {
        let mut map = env();
        map.remove(ENV_API_KEY);
        map.insert(String::from(ENV_API_KEY_ALT), String::from("sk-alt"));
        let config = Config::from_env_map(&map).unwrap();
        assert_eq!(config.api_key.as_deref(), Some("sk-alt"));
    }

    #[test]
    fn unknown_and_malformed_args_are_rejected() {
        let mut config = Config::from_env_map(&env()).unwrap();
        assert!(config.apply_args(&args(&["--goal"])).is_err());
        assert!(config.apply_args(&args(&["--nope"])).is_err());
        assert!(
            config
                .apply_args(&args(&["--goal", "x", "--max-steps", "0"]))
                .is_err()
        );
        assert!(
            config
                .apply_args(&args(&["--goal", "x", "--worker", "bad id"]))
                .is_err()
        );
        assert!(
            config
                .apply_args(&args(&["--goal", "x", "--ddl-ms", "400000"]))
                .is_err()
        );
        assert!(
            config
                .apply_args(&args(&["--goal", "x", "--base-url", "ftp://x"]))
                .is_err()
        );
    }

    #[test]
    fn goal_file_is_loaded() {
        let path = std::env::temp_dir().join(format!(
            "sekai-router-goal-{}-{}.txt",
            std::process::id(),
            1
        ));
        std::fs::write(&path, "  read IO4  \n").unwrap();
        let mut config = Config::from_env_map(&env()).unwrap();
        config
            .apply_args(&args(&["--goal-file", path.to_str().unwrap()]))
            .unwrap();
        assert_eq!(config.goal.as_deref(), Some("read IO4"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn debug_redacts_secrets() {
        let mut map = env();
        map.insert(String::from(ENV_MQTT_PASSWORD), String::from("mqtt-secret"));
        let config = Config::from_env_map(&map).unwrap();
        let text = format!("{config:?}");
        assert!(!text.contains("sk-test"));
        assert!(!text.contains("mqtt-secret"));
        assert!(text.contains("redacted"));
    }

    #[test]
    fn parse_help_and_version_before_env() {
        assert!(matches!(parse(&args(&["--help"])), Ok(Parsed::Help)));
        assert!(matches!(parse(&args(&["--version"])), Ok(Parsed::Version)));
    }
}
