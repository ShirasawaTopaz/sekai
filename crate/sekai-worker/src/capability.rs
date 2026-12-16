//! PC Worker 的宿主能力：系统时钟 + 能力注册（PC agent 工具/任务 + 可选 virtual GPIO）。
//!
//! 默认能力是 **PC agent**（不再默认注册 virtual GPIO）：
//!
//! - 工具（同步、短小）：`pc.read` / `pc.write`（文件读写）、`pc.ls`
//!   （目录列举）、`pc.info`（环境摘要）；
//! - 任务（协作式 poll，不长时间阻塞）：`pc.exec`（跨平台 shell，内部超时，
//!   `try_wait` 非阻塞推进 + 后台输出泵）、`pc.job`（子进程命令，`try_wait`
//!   推进、DDL 到期杀进程树）、`pc.ask`（经 [`PromptTransport`] 取 LLM 回答，
//!   阻塞调用放在独立线程，poll 非阻塞收结果）；保留 `echo` / `sleep`
//!   两个示范任务。
//!
//! ## 执行契约（B4.2–B4.7 / P1–P7）
//!
//! - **不阻塞帧循环**：`pc.exec`/`pc.job` 都是 Task，poll 只做 `try_wait`；
//!   一次 `pc.exec` 执行期间 Runtime 仍能处理其它命令。
//! - **stdin 隔离**：子进程一律 `.stdin(Stdio::null())`，不继承 Worker 的
//!   stdin（stdio 模式下那是 V1 帧流，`--llm dsh` 下是 prompt JSONL）。
//! - **进程树**：Unix 用 `process_group(0)` 建独立进程组，超时/取消时先
//!   `child.kill()` 再 `kill -KILL -<pgid>`；Windows 追加
//!   Job Object——孙进程不会成为孤儿继续占着管道。
//! - **输出泵**：先有界 join 读线程再取缓冲；没来得及收全时追加
//!   `[[truncated]]` 标记，尾部输出不会静默丢失。
//! - **编码**：结果统一 UTF-8 lossy（非法字节替换为 U+FFFD），配合 Router
//!   侧 `command_result_json` 的 `encoding` 字段（因此恒为 `utf8`）。
//!
//! virtual GPIO 改为 **opt-in**：CLI `--gpio esp32|stm32f1|stm32f4`（兼容别名
//! `--family`）显式开启，经 [`agent_registries_for`] 在 agent 能力之上追加
//! `gpio.*` 工具；[`host_registries`] 原样保留（gpio.* + echo/sleep，供
//! Router 侧环回测试等既有用法）。
//!
//! 输出预算：工具/任务结果统一 ≤ `MAX_PAYLOAD`（4096 字节，按 UTF-8 字符
//! 边界截断并追加 `[[truncated]]` 标记行；超时追加 `[[timeout after Nms]]`），
//! 避免 Stdout 编码时的 ResultTooLarge。

use std::cell::Cell;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sekai::sekai_clock::Clock;
use sekai::sekai_task::{TaskContext, TaskHandler, TaskPoll, TaskRegistry};
use sekai::sekai_tool::{ToolContext, ToolHandler, ToolRegistry};
use sekai::sekai_wire::{CommandError, ErrorCode, MAX_PAYLOAD};
use sekai_gpio::{ChipFamily, Level, PinId, VirtualGpio, register_tools};

use crate::llm_channel::{
    DshToolTransport, PromptError, PromptTransport, ask_timeout_ms, env_clamped_ms,
};
use crate::mini_json::Json;

// ---------------------------------------------------------------------------
// 系统时钟（原样保留）
// ---------------------------------------------------------------------------

/// 宿主系统时钟：单调时间取 `Instant`，墙上时间取 `SystemTime`。
///
/// [`Clock::calibrate_unix_ms`]（`sekai.set_time` 内置工具触发）通过维护一个
/// 校准偏移生效，且不影响单调时间基准——与 `sekai_clock` 的时间约定一致。
#[derive(Debug, Clone)]
pub struct SystemClock {
    started: Instant,
    offset_ms: Cell<i128>,
}

impl SystemClock {
    /// 以当前时刻创建。
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            offset_ms: Cell::new(0),
        }
    }

    /// 未校准时的墙上时间（Unix 毫秒）；取不到系统时间时返回 0。
    fn raw_unix_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0)
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn monotonic_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn unix_ms(&self) -> Option<u64> {
        let raw = self.raw_unix_ms() as i128 + self.offset_ms.get();
        u64::try_from(raw.max(0)).ok()
    }

    fn calibrate_unix_ms(&self, unix_ms: u64) {
        self.offset_ms
            .set(unix_ms as i128 - self.raw_unix_ms() as i128);
    }
}

// ---------------------------------------------------------------------------
// PC agent 能力注册表
// ---------------------------------------------------------------------------

/// LLM prompt 通道模式（CLI `--llm` 与 `pc.info` 的 `llm=` 行）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmMode {
    /// TCP JSONL 到 Router ingress（默认 connect 模式）。
    Router,
    /// 进程 stdin/stdout JSONL，经安装本 Worker 的 DSH 插件中转。
    Dsh,
    /// 未启用（`pc.ask` 调用即失败并给提示）。
    Off,
}

impl LlmMode {
    /// 解析 CLI 取值（`router` / `dsh` / `off`）。
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "router" => Some(Self::Router),
            "dsh" => Some(Self::Dsh),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// 标签文本（`pc.info` 输出用）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Router => "router",
            Self::Dsh => "dsh",
            Self::Off => "off",
        }
    }
}

/// gpio 家族的 `pc.info` 标签。
fn gpio_label(gpio: Option<ChipFamily>) -> &'static str {
    match gpio {
        Some(ChipFamily::Esp32) => "esp32",
        Some(ChipFamily::Stm32F1) => "stm32f1",
        Some(ChipFamily::Stm32F4) => "stm32f4",
        None => "none",
    }
}

/// 构造 PC Worker 的默认 agent 能力：pc.* 工具 + echo/sleep/pc.exec/pc.job/pc.ask 任务。
///
/// `llm` 为 `pc.ask` 使用的 prompt 通道；`None` 时 `pc.ask` 仍注册，调用即
/// 失败并给出 `--llm` 提示。注意：本入口无法区分通道具体类型，
/// `pc.info` 的 `llm=` 行在有通道时统一标 `router`；CLI 组装请用
/// [`agent_registries_for`] 传入真实模式与可选 gpio。
pub fn agent_registries(
    llm: Option<Arc<dyn PromptTransport>>,
) -> Result<(TaskRegistry, ToolRegistry), String> {
    let mode = if llm.is_some() {
        LlmMode::Router
    } else {
        LlmMode::Off
    };
    agent_registries_for(llm, mode, None)
}

/// 组装完整能力注册表（含虚拟 GPIO 初始外部电平注入，P12）。
///
/// 与 [`agent_registries_for`] 相同，多一个 `gpio_inputs`：`(PinId, Level)`
/// 列表用于给虚拟 GPIO 注入初始外部电平（CLI `--gpio-inputs IO4=1`）。
/// `gpio_inputs` 为空切片时行为与旧入口完全一致；`gpio` 为 `None` 时忽略。
///
/// - `pc.exec` 是 **Task**（不阻塞帧循环、可被 DDL 打断）；名字与参数不变，
///   Router 侧按 Hello 的 tasks 列表自动路由即可；
/// - `mode` 决定 `pc.info` 的 `llm=` 行标签；
/// - `gpio` 为 `Some` 时在 agent 工具之上追加 `gpio.*`（`--gpio` opt-in）。
pub fn agent_registries_for_inputs(
    llm: Option<Arc<dyn PromptTransport>>,
    mode: LlmMode,
    gpio: Option<ChipFamily>,
    gpio_inputs: &[(PinId, Level)],
) -> Result<(TaskRegistry, ToolRegistry), String> {
    agent_registries_for_inputs_with_dsh_tools(llm, mode, gpio, gpio_inputs, None)
}

/// 组装完整能力注册表，并可选追加 **DSH 工具桥**（`dsh.call` / `dsh.tools`）。
///
/// 与 [`agent_registries_for_inputs`] 相同，additive 多一个 `dsh_tools`：
/// 仅当 `Some` 时注册两个 **Task**（不阻塞帧循环：阻塞调用放独立线程 + mpsc，
/// 任务 DDL 到期/Drop 时置取消标志）：
///
/// - `dsh.call`：参数为 JSON `{"tool":"<name>","arguments":<任意 JSON，缺省 {}>,
///   "timeout_ms":<可选>}`；`tool` 必填非空；`timeout_ms` 缺省取
///   [`dsh_tool_timeout_ms`]（env `SEKAI_DSH_TOOL_MS`，默认 300000，钳制
///   1000..=600000）；
/// - `dsh.tools`：参数忽略；输出每行 `name — 描述`（描述取首行、最多 200
///   字符），结果统一 ≤ [`MAX_PAYLOAD`] 并按字符边界截断 + `[[truncated]]`；
/// - `pc.info` 的 `dsh_tools=` 行报告 `on`/`off`。
///
/// DSH 侧错误码映射：`timeout`/`cancelled` → Timeout，`invalid_arguments` →
/// InvalidArgument，`disabled`/`no_agent`/`unavailable` → Unsupported，其余
///（含 `policy_denied`/`unknown_tool`/`bridge_error`）→ Internal。
pub fn agent_registries_for_inputs_with_dsh_tools(
    llm: Option<Arc<dyn PromptTransport>>,
    mode: LlmMode,
    gpio: Option<ChipFamily>,
    gpio_inputs: &[(PinId, Level)],
    dsh_tools: Option<Arc<dyn DshToolTransport>>,
) -> Result<(TaskRegistry, ToolRegistry), String> {
    let mut tools = ToolRegistry::new();
    tools
        .register("pc.read", PcReadTool)
        .map_err(|error| format!("注册 pc.read 失败：{error}"))?;
    tools
        .register("pc.write", PcWriteTool)
        .map_err(|error| format!("注册 pc.write 失败：{error}"))?;
    tools
        .register("pc.ls", PcLsTool)
        .map_err(|error| format!("注册 pc.ls 失败：{error}"))?;
    tools
        .register(
            "pc.info",
            PcInfoTool {
                llm: mode.as_str(),
                gpio: gpio_label(gpio),
                dsh_tools: if dsh_tools.is_some() { "on" } else { "off" },
            },
        )
        .map_err(|error| format!("注册 pc.info 失败：{error}"))?;
    if let Some(family) = gpio {
        // `with_inputs` 校验引脚存在/未保留；空输入等价于 `VirtualGpio::new`。
        let port = VirtualGpio::with_inputs(family, gpio_inputs)
            .map_err(|error| format!("注册 gpio 工具失败：{error}"))?;
        register_tools(&mut tools, port).map_err(|error| format!("注册 gpio 工具失败：{error}"))?;
    }

    let mut tasks = TaskRegistry::new();
    tasks
        .register("echo", |args: &[u8]| {
            Ok(Box::new(EchoTask {
                args: args.to_vec(),
            }) as Box<dyn TaskHandler>)
        })
        .map_err(|error| format!("注册 echo 任务失败：{error}"))?;
    tasks
        .register("sleep", |args: &[u8]| {
            let text = core::str::from_utf8(args).map_err(|_| {
                CommandError::new(ErrorCode::InvalidArgument, "sleep 参数必须是毫秒文本")
            })?;
            let millis: u64 = text.trim().parse().map_err(|_| {
                CommandError::new(ErrorCode::InvalidArgument, "sleep 参数必须是毫秒文本")
            })?;
            if millis > 3_600_000 {
                return Err(CommandError::new(
                    ErrorCode::InvalidArgument,
                    "sleep 时长不能超过 1 小时",
                ));
            }
            Ok(Box::new(SleepTask {
                until_ms: None,
                duration_ms: millis,
            }) as Box<dyn TaskHandler>)
        })
        .map_err(|error| format!("注册 sleep 任务失败：{error}"))?;
    tasks
        .register("pc.exec", |args: &[u8]| {
            let text = core::str::from_utf8(args).map_err(|_| {
                CommandError::new(ErrorCode::InvalidArgument, "pc.exec 参数必须是 UTF-8 文本")
            })?;
            let command = text.trim();
            if command.is_empty() {
                return Err(CommandError::new(
                    ErrorCode::InvalidArgument,
                    "pc.exec 参数为空：应提供命令文本（如 echo hello）",
                ));
            }
            let (child, sink) = spawn_command(command, EXEC_SINK_CAP, false).map_err(|error| {
                CommandError::new(
                    ErrorCode::InvalidArgument,
                    format!("pc.exec 启动命令失败：{error}"),
                )
            })?;
            Ok(Box::new(ExecTask {
                child: Some(child),
                sink,
                started: Instant::now(),
                timeout_ms: exec_timeout_ms(),
            }) as Box<dyn TaskHandler>)
        })
        .map_err(|error| format!("注册 pc.exec 任务失败：{error}"))?;
    tasks
        .register("pc.job", |args: &[u8]| {
            let text = core::str::from_utf8(args).map_err(|_| {
                CommandError::new(ErrorCode::InvalidArgument, "pc.job 参数必须是 UTF-8 文本")
            })?;
            let command = text.trim();
            if command.is_empty() {
                return Err(CommandError::new(
                    ErrorCode::InvalidArgument,
                    "pc.job 参数为空：应提供命令文本（如 echo hello）",
                ));
            }
            let (child, sink) = spawn_command(command, JOB_SINK_CAP, true).map_err(|error| {
                CommandError::new(
                    ErrorCode::InvalidArgument,
                    format!("pc.job 启动命令失败：{error}"),
                )
            })?;
            Ok(Box::new(JobTask {
                child: Some(child),
                sink,
            }) as Box<dyn TaskHandler>)
        })
        .map_err(|error| format!("注册 pc.job 任务失败：{error}"))?;
    let llm_for_task = llm;
    tasks
        .register("pc.ask", move |args: &[u8]| {
            let text = core::str::from_utf8(args).map_err(|_| {
                CommandError::new(ErrorCode::InvalidArgument, "pc.ask 参数必须是 UTF-8 文本")
            })?;
            let prompt = text.trim();
            if prompt.is_empty() {
                return Err(CommandError::new(
                    ErrorCode::InvalidArgument,
                    "pc.ask 参数为空：应提供 prompt 文本",
                ));
            }
            let Some(transport) = llm_for_task.clone() else {
                return Err(CommandError::new(
                    ErrorCode::InvalidArgument,
                    "llm 通道未启用：pc.ask 需要 prompt 通道，\
                     用 --llm router（经 Router 调 LLM）或 --llm dsh（经 DSH 插件中转）\
                     启动 sekai-worker 后重试",
                ));
            };
            // 阻塞的 ask 放独立线程；poll 只做非阻塞收结果。
            // prompt 先拥有化（args 借用不能逃出工厂闭包）；取消标志让任务
            // 到期/Drop 时线程能退出阻塞中的 socket / condvar 等待（P8）。
            let prompt = String::from(prompt);
            let cancelled = Arc::new(AtomicBool::new(false));
            let thread_cancelled = cancelled.clone();
            let (sender, receiver) = mpsc::channel();
            thread::spawn(move || {
                let result = transport.ask_cancellable(&prompt, &thread_cancelled);
                let _ = sender.send(result);
            });
            Ok(Box::new(AskTask {
                receiver,
                started: Instant::now(),
                timeout_ms: ask_timeout_ms(),
                cancelled,
            }) as Box<dyn TaskHandler>)
        })
        .map_err(|error| format!("注册 pc.ask 任务失败：{error}"))?;

    // DSH 工具桥：仅显式注入传输时注册（`--dsh-tools`）。两个都是 Task，
    // 阻塞调用在独立线程，poll 只做非阻塞收结果（与 pc.ask 同构）。
    if let Some(transport) = dsh_tools {
        let call_transport = transport.clone();
        tasks
            .register("dsh.call", move |args: &[u8]| {
                let (tool, arguments, timeout_ms) = parse_dsh_call_args(args)?;
                let transport = call_transport.clone();
                let cancelled = Arc::new(AtomicBool::new(false));
                let thread_cancelled = cancelled.clone();
                let (sender, receiver) = mpsc::channel();
                thread::spawn(move || {
                    let result =
                        transport.call_tool(&tool, &arguments, timeout_ms, &thread_cancelled);
                    let _ = sender.send(result);
                });
                Ok(Box::new(DshCallTask {
                    receiver,
                    started: Instant::now(),
                    timeout_ms,
                    cancelled,
                }) as Box<dyn TaskHandler>)
            })
            .map_err(|error| format!("注册 dsh.call 任务失败：{error}"))?;

        let list_timeout_ms = DSH_TOOLS_LIST_TIMEOUT_MS;
        tasks
            .register("dsh.tools", move |_args: &[u8]| {
                let transport = transport.clone();
                let cancelled = Arc::new(AtomicBool::new(false));
                let thread_cancelled = cancelled.clone();
                let (sender, receiver) = mpsc::channel();
                thread::spawn(move || {
                    let result = transport.list_tools(list_timeout_ms, &thread_cancelled);
                    let _ = sender.send(result);
                });
                Ok(Box::new(DshToolsTask {
                    receiver,
                    started: Instant::now(),
                    timeout_ms: list_timeout_ms,
                    cancelled,
                }) as Box<dyn TaskHandler>)
            })
            .map_err(|error| format!("注册 dsh.tools 任务失败：{error}"))?;
    }
    Ok((tasks, tools))
}

/// 组装完整能力注册表：PC agent 能力（pc.* 工具/任务）+ 可选 gpio 工具。
///
/// 不带 GPIO 外部电平注入的兼容入口；等价于
/// [`agent_registries_for_inputs`] 传入空 `gpio_inputs`。
pub fn agent_registries_for(
    llm: Option<Arc<dyn PromptTransport>>,
    mode: LlmMode,
    gpio: Option<ChipFamily>,
) -> Result<(TaskRegistry, ToolRegistry), String> {
    agent_registries_for_inputs(llm, mode, gpio, &[])
}

/// 构造 PC Worker 的能力注册表：virtual GPIO 工具 + `echo`/`sleep` 任务。
///
/// 原样保留（Router 侧环回测试等既有用法）。默认能力请用
/// [`agent_registries`] / [`agent_registries_for`]；CLI 的 `--gpio` 在 agent
/// 能力之上追加 gpio 工具，等价于 `agent_registries_for(.., Some(family))`。
///
/// `family` 决定虚拟 GPIO 的引脚表（`esp32` / `stm32f1` / `stm32f4`）。
pub fn host_registries(family: ChipFamily) -> Result<(TaskRegistry, ToolRegistry), String> {
    let mut tools = ToolRegistry::new();
    register_tools(&mut tools, VirtualGpio::new(family))
        .map_err(|error| format!("注册 gpio 工具失败：{error}"))?;

    let mut tasks = TaskRegistry::new();
    tasks
        .register("echo", |args: &[u8]| {
            Ok(Box::new(EchoTask {
                args: args.to_vec(),
            }) as Box<dyn TaskHandler>)
        })
        .map_err(|error| format!("注册 echo 任务失败：{error}"))?;
    tasks
        .register("sleep", |args: &[u8]| {
            let text = core::str::from_utf8(args).map_err(|_| {
                CommandError::new(ErrorCode::InvalidArgument, "sleep 参数必须是毫秒文本")
            })?;
            let millis: u64 = text.trim().parse().map_err(|_| {
                CommandError::new(ErrorCode::InvalidArgument, "sleep 参数必须是毫秒文本")
            })?;
            if millis > 3_600_000 {
                return Err(CommandError::new(
                    ErrorCode::InvalidArgument,
                    "sleep 时长不能超过 1 小时",
                ));
            }
            Ok(Box::new(SleepTask {
                until_ms: None,
                duration_ms: millis,
            }) as Box<dyn TaskHandler>)
        })
        .map_err(|error| format!("注册 sleep 任务失败：{error}"))?;
    Ok((tasks, tools))
}

// ---------------------------------------------------------------------------
// 输出预算与组装
// ---------------------------------------------------------------------------

/// `pc.exec` 内部超时（env `SEKAI_PC_EXEC_MS`，100..=300000）。
fn exec_timeout_ms() -> u64 {
    env_clamped_ms("SEKAI_PC_EXEC_MS", 10_000, 100, 300_000)
}

/// `pc.read` 的内容上限（字节）；先按 metadata 判定再 `take(N)` 有界读。
const MAX_READ_BYTES: usize = 4_000;

/// `pc.ls` 的行数上限。
const MAX_LS_LINES: usize = 200;

/// `pc.ls` 的 UTF-8 字节上限：叠加行数上限，给 4096 字节的 V1 帧留余量
/// （超出 `MAX_PAYLOAD` 的 payload 会被 Runtime 直接判 `ResultTooLarge`，
/// 所以必须在工具内截断）。
const MAX_LS_BYTES: usize = 3_500;

/// `pc.exec` 的累积缓冲上限（最终结果仍截到 `MAX_PAYLOAD`）。
const EXEC_SINK_CAP: usize = 64 * 1024;

/// `pc.job` 的累积缓冲上限：预留 `exit=N\n` 头行与 `[[truncated]]` 标记行的
/// 空间，使最终组装恒 ≤ `MAX_PAYLOAD`，尾部不再被二次截断。
const JOB_SINK_CAP: usize = MAX_PAYLOAD - 32;

/// 任务 Pending 时建议的下次 poll 间隔（毫秒）。
const JOB_POLL_MS: u32 = 20;
const ASK_POLL_MS: u32 = 50;

/// 进程结束后等待管道吸干的上限（毫秒）。
const PUMP_GRACE_MS: u64 = 200;

/// 截断标记行。
const MARKER_TRUNCATED: &str = "[[truncated]]";

/// 按 UTF-8 字符边界把字节切片截到 ≤ `limit` 字节；返回 (切片, 是否截断)。
fn truncate_utf8(bytes: &[u8], limit: usize) -> (&[u8], bool) {
    if bytes.len() <= limit {
        return (bytes, false);
    }
    // 回退到字符首字节：UTF-8 续字节形如 10xxxxxx。
    let mut end = limit.min(bytes.len());
    while end > 0 && (bytes[end] & 0xC0) == 0x80 {
        end -= 1;
    }
    (&bytes[..end], true)
}

/// 组装 `head + body`，总长 ≤ `limit`（UTF-8 字符边界截断 body）。
///
/// - `body` 先做 **UTF-8 lossy** 归一（非法字节替换为 U+FFFD）：PC agent 的
///   结果契约是"UTF-8 文本"，Windows `cmd /C` 重定向可能是 OEM 代码页，
///   不能把非法字节原样交给 Router；
/// - `body_truncated`：累积阶段已丢过字节（尾部滑窗等）→ 追加
///   `[[truncated]]` 标记行；
/// - `timed_out_ms`：内部超时 → 追加 `[[timeout after Nms]]` 标记行；
/// - 超预算时截断 body（同样追加 `[[truncated]]`）。
fn assemble_bounded(
    head: &str,
    body: &[u8],
    body_truncated: bool,
    timed_out_ms: Option<u64>,
    limit: usize,
) -> Vec<u8> {
    let lossy = String::from_utf8_lossy(body);
    let body = lossy.as_bytes();
    let timeout_line = timed_out_ms.map(|ms| format!("\n[[timeout after {ms}ms]]"));
    let truncated_line = "\n[[truncated]]";
    let marker_len = usize::from(body_truncated) * truncated_line.len()
        + timeout_line.as_deref().map_or(0, |line| line.len());
    if head.len() + body.len() + marker_len <= limit {
        let mut out = Vec::with_capacity(head.len() + body.len() + marker_len);
        out.extend_from_slice(head.as_bytes());
        out.extend_from_slice(body);
        if body_truncated {
            out.extend_from_slice(truncated_line.as_bytes());
        }
        if let Some(line) = &timeout_line {
            out.extend_from_slice(line.as_bytes());
        }
        return out;
    }
    // 超预算：截断 body，头部与标记行完整保留。
    let budget = limit.saturating_sub(
        head.len() + truncated_line.len() + timeout_line.as_deref().map_or(0, |line| line.len()),
    );
    let (kept, _) = truncate_utf8(body, budget);
    let mut out = Vec::with_capacity(limit);
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(kept);
    out.extend_from_slice(truncated_line.as_bytes());
    if let Some(line) = &timeout_line {
        out.extend_from_slice(line.as_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// 子进程基础设施（pc.exec / pc.job 共用）
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod windows_process;

struct ShellChild {
    child: Child,
    #[cfg(windows)]
    job: windows_process::Job,
}

/// A child whose process group or Job Object is terminated when its owner drops it.
pub struct ManagedChild(ShellChild);

impl ManagedChild {
    pub fn spawn(command: &mut Command) -> std::io::Result<Self> {
        spawn_process(command).map(Self)
    }

    pub fn child(&mut self) -> &mut Child {
        &mut self.0.child
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        kill_process_tree(&mut self.0);
    }
}

/// 跨平台 shell 启动：Windows `cmd /C <command>`，其余 `sh -c <command>`。
///
/// - `stdin` 一律接 `NUL` / `/dev/null`：子进程**不得继承** Worker 的 stdin
///   （stdio 模式下 stdin 是 V1 帧流，`--llm dsh` 下是 prompt JSONL，
///   继承会让子进程抢走帧/响应）；
/// - Unix 上让子进程成为新进程组组长（`process_group(0)`，pgid == 子进程
///   pid），超时/取消时由 [`kill_process_tree`] 按进程组杀整棵树。
fn spawn_shell(command: &str) -> std::io::Result<ShellChild> {
    spawn_shell_in(command, None)
}

fn spawn_shell_in(command: &str, workspace: Option<&Path>) -> std::io::Result<ShellChild> {
    #[cfg(windows)]
    let mut builder = {
        use std::os::windows::process::CommandExt;

        let mut builder = Command::new("cmd");
        // cmd parses /C itself. /S strips the outer pair of quotes and preserves
        // quotes inside the command, including paths and PowerShell arguments.
        builder
            .args(["/D", "/S", "/C"])
            .raw_arg(format!("\"{command}\""));
        builder
    };
    #[cfg(not(windows))]
    let mut builder = {
        let mut builder = Command::new("sh");
        builder.arg("-c").arg(command);
        builder
    };
    builder
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(workspace) = workspace {
        builder.current_dir(workspace).env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
            if let Some(value) = std::env::var_os(key) {
                builder.env(key, value);
            }
        }
    }
    spawn_process(&mut builder)
}

fn spawn_process(builder: &mut Command) -> std::io::Result<ShellChild> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        builder.process_group(0);
    }
    #[cfg(windows)]
    {
        let (child, job) = windows_process::spawn(builder)?;
        Ok(ShellChild { child, job })
    }
    #[cfg(not(windows))]
    {
        Ok(ShellChild {
            child: builder.spawn()?,
        })
    }
}

/// 启动命令并挂好输出泵：返回 (子进程, 累积缓冲)。
///
/// `keep_tail`：`false` 保留头部（pc.exec），`true` 只留尾部（pc.job）。
fn spawn_command(
    command: &str,
    cap: usize,
    keep_tail: bool,
) -> std::io::Result<(ShellChild, Arc<OutputSink>)> {
    let child = spawn_shell(command)?;
    Ok(capture_command(child, cap, keep_tail))
}

fn capture_command(
    mut child: ShellChild,
    cap: usize,
    keep_tail: bool,
) -> (ShellChild, Arc<OutputSink>) {
    let sink = OutputSink::new(cap, keep_tail);
    spawn_pipe_pump(
        child.child.stdout.take().expect("stdout 已 piped"),
        sink.clone(),
    );
    spawn_pipe_pump(
        child.child.stderr.take().expect("stderr 已 piped"),
        sink.clone(),
    );
    (child, sink)
}

pub struct WorkspaceCommandResult {
    pub exit_code: Option<i32>,
    pub output: String,
    pub truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
}

/// Execute a user-approved command with the same process containment as Worker tasks.
pub fn run_workspace_command(
    workspace: &Path,
    command: &str,
    deadline: Instant,
    is_cancelled: impl Fn() -> bool,
) -> std::io::Result<WorkspaceCommandResult> {
    let mut cancelled = is_cancelled();
    let mut timed_out = Instant::now() >= deadline;
    if cancelled || timed_out {
        return Ok(WorkspaceCommandResult {
            exit_code: None,
            output: String::new(),
            truncated: false,
            timed_out,
            cancelled,
        });
    }
    let (mut child, sink) =
        capture_command(spawn_shell_in(command, Some(workspace))?, 64 * 1024, false);
    let status = loop {
        cancelled = is_cancelled();
        timed_out = Instant::now() >= deadline;
        if cancelled || timed_out {
            kill_process_tree(&mut child);
            break Ok(None);
        }
        match child.child.try_wait() {
            Ok(Some(status)) => {
                terminate_descendants(&child);
                break Ok(status.code());
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                kill_process_tree(&mut child);
                break Err(error);
            }
        }
    }?;
    let (output, truncated) = finish_output(&sink, 2, Duration::from_millis(250));
    Ok(WorkspaceCommandResult {
        exit_code: status,
        output: String::from_utf8_lossy(&output).into_owned(),
        truncated,
        timed_out,
        cancelled,
    })
}

/// 杀掉子进程及其整棵进程树（超时/取消/任务丢弃路径）。
///
/// 平台顺序不同（原因见各分支注释）：
///
/// - Windows：Job Object 跟踪整个进程树，直接终止 Job。
/// - Unix：子进程由 [`spawn_shell`] 以 `process_group(0)` 启动，向整个进程组发送 SIGKILL。
///
/// 最后 `wait()` 收割直接子进程，避免僵尸。
fn kill_process_tree(child: &mut ShellChild) {
    terminate_descendants(child);
    let _ = child.child.kill();
    let _ = child.child.wait();
}

fn terminate_descendants(child: &ShellChild) {
    #[cfg(windows)]
    {
        child.job.terminate();
    }
    #[cfg(unix)]
    {
        // SAFETY: spawn_shell creates a process group with this child's PID.
        unsafe { libc::kill(-(child.child.id() as libc::pid_t), libc::SIGKILL) };
    }
}

/// 子进程输出累积缓冲：读线程并发追加；达到 `cap` 后按模式保留头部或尾部。
struct OutputSink {
    data: Mutex<Vec<u8>>,
    truncated: AtomicBool,
    closed: AtomicUsize,
    cap: usize,
    keep_tail: bool,
}

impl OutputSink {
    /// `keep_tail=false`（pc.exec，取头部）或 `true`（pc.job，只留尾部）。
    fn new(cap: usize, keep_tail: bool) -> Arc<Self> {
        Arc::new(Self {
            data: Mutex::new(Vec::new()),
            truncated: AtomicBool::new(false),
            closed: AtomicUsize::new(0),
            cap,
            keep_tail,
        })
    }

    /// 追加一批输出；可能整块丢弃/滑窗，标记 `truncated`。
    fn push(&self, bytes: &[u8]) {
        let mut data = self.data.lock().unwrap();
        if self.keep_tail {
            data.extend_from_slice(bytes);
            if data.len() > self.cap {
                let mut start = data.len() - self.cap;
                // 头部落点若是 UTF-8 续字节则右移到字符边界。
                while start < data.len() && (data[start] & 0xC0) == 0x80 {
                    start += 1;
                }
                data.drain(..start);
                self.truncated.store(true, Ordering::Relaxed);
            }
        } else if data.len() >= self.cap {
            self.truncated.store(true, Ordering::Relaxed);
        } else if data.len() + bytes.len() > self.cap {
            let room = self.cap - data.len();
            data.extend_from_slice(&bytes[..room]);
            self.truncated.store(true, Ordering::Relaxed);
        } else {
            data.extend_from_slice(bytes);
        }
    }

    /// 取走当前累积内容与「是否丢过字节」标记。
    fn take(&self) -> (Vec<u8>, bool) {
        let data = std::mem::take(&mut *self.data.lock().unwrap());
        (data, self.truncated.load(Ordering::Relaxed))
    }

    /// 登记一个泵线程结束。
    fn close_pump(&self) {
        self.closed.fetch_add(1, Ordering::Relaxed);
    }

    /// 有界等待全部（`pumps` 个）泵线程结束；超时返回 false（读线程自然退出，
    /// 不阻塞调用方——孙进程可能还握着管道）。
    fn wait_pumps(&self, pumps: usize, upto: Duration) -> bool {
        let deadline = Instant::now() + upto;
        while self.closed.load(Ordering::Relaxed) < pumps {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        true
    }
}

/// 收尾输出：先有界 join 读线程（[`OutputSink::wait_pumps`]），再取走缓冲。
///
/// 若宽限期内泵线程没有全部结束（孙进程还握着管道、输出未写完等），
/// 强制 `truncated=true`：宁可给调用方一个 `[[truncated]]` 标记，也不能
/// 静默丢失 `take()` 之后才到达的尾部输出（B4.4/P4）。
fn finish_output(sink: &Arc<OutputSink>, pumps: usize, grace: Duration) -> (Vec<u8>, bool) {
    let joined = sink.wait_pumps(pumps, grace);
    let (body, truncated) = sink.take();
    (body, truncated || !joined)
}

/// 把一个管道的输出泵进 sink（独立线程；进程退出/被杀后管道 EOF 自然结束）。
fn spawn_pipe_pump<R: Read + Send + 'static>(mut reader: R, sink: Arc<OutputSink>) {
    thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => sink.push(&buffer[..n]),
            }
        }
        sink.close_pump();
    });
}

/// 从 args 解析「首行路径」（整体 trim；空路径报错）。
fn args_path(args: &[u8]) -> Result<String, CommandError> {
    let text = core::str::from_utf8(args)
        .map_err(|_| CommandError::new(ErrorCode::InvalidArgument, "参数必须是 UTF-8 文本"))?;
    let first_line = text.split('\n').next().unwrap_or("").trim();
    if first_line.is_empty() {
        return Err(CommandError::new(
            ErrorCode::InvalidArgument,
            "首行路径为空：应在首行提供文件/目录路径",
        ));
    }
    Ok(String::from(first_line))
}

// ---------------------------------------------------------------------------
// pc.* 工具
// ---------------------------------------------------------------------------

/// `pc.read`：有界读文件（≤4000 字节）+ `[[truncated]]`，输出 UTF-8 lossy。
struct PcReadTool;

impl ToolHandler for PcReadTool {
    fn call(&mut self, ctx: &mut ToolContext<'_>) -> Result<Vec<u8>, CommandError> {
        let path = args_path(ctx.args)?;
        let (bytes, file_truncated) = read_bounded(&path)?;
        // 编码契约：结果恒为合法 UTF-8（非法字节替换为 U+FFFD）。
        let lossy = String::from_utf8_lossy(&bytes);
        let (kept, cut) = truncate_utf8(lossy.as_bytes(), MAX_READ_BYTES);
        let mut out = Vec::with_capacity(kept.len() + MARKER_TRUNCATED.len() + 1);
        out.extend_from_slice(kept);
        if file_truncated || cut {
            out.push(b'\n');
            out.extend_from_slice(MARKER_TRUNCATED.as_bytes());
        }
        Ok(out)
    }
}

/// 有界读文件：先 `metadata.len()` 判定，再 `take(MAX_READ_BYTES + 1)` 读。
///
/// 不把整个文件读进内存（B4.6/P6）：日志/二进制文件可能很大；metadata 已
/// 超限时直接标记 truncated。多读 1 字节是为了在 metadata 不可信（/proc、
/// 特殊文件）时仍能判断"后面还有内容"，同时恰好 `MAX_READ_BYTES` 字节的
/// 文件不会被误标截断。
fn read_bounded(path: &str) -> Result<(Vec<u8>, bool), CommandError> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        CommandError::new(
            ErrorCode::InvalidArgument,
            format!("pc.read 无法读取 {path}：{error}"),
        )
    })?;
    let declared = metadata.len();
    let file = File::open(path).map_err(|error| {
        CommandError::new(
            ErrorCode::InvalidArgument,
            format!("pc.read 无法读取 {path}：{error}"),
        )
    })?;
    let capacity = declared.min(MAX_READ_BYTES as u64) as usize + 1;
    let mut bytes = Vec::with_capacity(capacity);
    file.take(MAX_READ_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            CommandError::new(
                ErrorCode::InvalidArgument,
                format!("pc.read 读取 {path} 失败：{error}"),
            )
        })?;
    let truncated = declared > MAX_READ_BYTES as u64 || bytes.len() > MAX_READ_BYTES;
    Ok((bytes, truncated))
}

/// `pc.write`：首行路径 + 其余全部内容，覆盖写（不建父目录），输出字节数。
struct PcWriteTool;

impl ToolHandler for PcWriteTool {
    fn call(&mut self, ctx: &mut ToolContext<'_>) -> Result<Vec<u8>, CommandError> {
        let text = core::str::from_utf8(ctx.args).map_err(|_| {
            CommandError::new(ErrorCode::InvalidArgument, "pc.write 参数必须是 UTF-8 文本")
        })?;
        let (path_line, content) = match text.split_once('\n') {
            Some((path_line, content)) => (path_line, content),
            None => (text, ""),
        };
        let path = path_line.trim();
        if path.is_empty() {
            return Err(CommandError::new(
                ErrorCode::InvalidArgument,
                "pc.write 首行路径为空：应在首行提供文件路径",
            ));
        }
        std::fs::write(path, content.as_bytes()).map_err(|error| {
            CommandError::new(
                ErrorCode::InvalidArgument,
                format!("pc.write 无法写入 {path}：{error}（父目录不存在时不会自动创建）"),
            )
        })?;
        Ok(format!("written={}", content.len()).into_bytes())
    }
}

/// `pc.ls`：列举目录，`d <name>` / `f <name>` 每行一项。
///
/// 同时受行数（[`MAX_LS_LINES`]）与 UTF-8 字节数（[`MAX_LS_BYTES`]）约束：
/// 任一超限即停止并追加 `[[truncated]]`（B4.5/P5）。只限行数时，目录项
/// 多/名字长会超过 V1 的 4096 字节载荷上限，Runtime 会回 `ResultTooLarge`。
struct PcLsTool;

impl ToolHandler for PcLsTool {
    fn call(&mut self, ctx: &mut ToolContext<'_>) -> Result<Vec<u8>, CommandError> {
        let path = args_path(ctx.args)?;
        let entries = std::fs::read_dir(&path).map_err(|error| {
            CommandError::new(
                ErrorCode::InvalidArgument,
                format!("pc.ls 无法列举 {path}：{error}"),
            )
        })?;
        let mut rows: Vec<(bool, String)> = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| {
                CommandError::new(
                    ErrorCode::Internal,
                    format!("pc.ls 读取目录项失败：{error}"),
                )
            })?;
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            rows.push((is_dir, entry.file_name().to_string_lossy().into_owned()));
        }
        rows.sort_by(|a, b| a.1.cmp(&b.1));
        // 预留标记行（含换行）的字节预算。
        let marker_len = MARKER_TRUNCATED.len() + 1;
        let mut out = String::new();
        let mut truncated = false;
        for (index, (is_dir, name)) in rows.iter().enumerate() {
            if index >= MAX_LS_LINES {
                truncated = true;
                break;
            }
            let row_len = 2 + name.len() + 1; // "d " + name + "\n"
            if out.len() + row_len + marker_len > MAX_LS_BYTES {
                truncated = true;
                break;
            }
            out.push_str(if *is_dir { "d " } else { "f " });
            out.push_str(name);
            out.push('\n');
        }
        if truncated {
            out.push_str(MARKER_TRUNCATED);
            out.push('\n');
        }
        Ok(out.into_bytes())
    }
}

/// `pc.info`：环境摘要（os/host/cwd/pid/llm/gpio）。
struct PcInfoTool {
    llm: &'static str,
    gpio: &'static str,
    dsh_tools: &'static str,
}

impl ToolHandler for PcInfoTool {
    fn call(&mut self, _ctx: &mut ToolContext<'_>) -> Result<Vec<u8>, CommandError> {
        let host = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| String::from("unknown"));
        let cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| String::from("unknown"));
        let mut text = format!(
            "os={}\nhost={}\ncwd={}\npid={}\nllm={}\ndsh_tools={}\ngpio={}\n",
            std::env::consts::OS,
            host,
            cwd,
            std::process::id(),
            self.llm,
            self.dsh_tools,
            self.gpio,
        );
        if let Some(available) = std::env::current_dir()
            .ok()
            .and_then(|path| disk_free(&path))
        {
            use std::fmt::Write as _;
            let _ = writeln!(text, "disk_free_bytes={available}");
        }
        Ok(text.into_bytes())
    }
}

#[cfg(windows)]
fn disk_free(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            path: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }
    let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0;
    // Windows accepts null pointers for the two unrequested totals.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(available)
}

#[cfg(unix)]
fn disk_free(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the output on success.
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    (stat.f_bavail as u64).checked_mul(stat.f_frsize as u64)
}

// ---------------------------------------------------------------------------
// 任务
// ---------------------------------------------------------------------------

/// `echo` 任务：一个 poll 周期内原样返回参数。
struct EchoTask {
    args: Vec<u8>,
}

impl TaskHandler for EchoTask {
    fn poll(&mut self, ctx: &mut TaskContext<'_>) -> TaskPoll {
        if ctx.is_expired() {
            return TaskPoll::Failed(CommandError::from(ErrorCode::Timeout));
        }
        TaskPoll::Done(self.args.clone())
    }
}

/// `sleep` 任务：协作式等待指定毫秒后完成，验证 Pending→Done 的多周期推进。
struct SleepTask {
    until_ms: Option<u64>,
    duration_ms: u64,
}

impl TaskHandler for SleepTask {
    fn poll(&mut self, ctx: &mut TaskContext<'_>) -> TaskPoll {
        let until = *self
            .until_ms
            .get_or_insert_with(|| ctx.now_mono_ms + self.duration_ms);
        if ctx.now_mono_ms >= until {
            TaskPoll::Done(Vec::new())
        } else {
            TaskPoll::Pending {
                wake_after_ms: (until - ctx.now_mono_ms).min(u32::MAX as u64) as u32,
            }
        }
    }
}

/// `pc.job` 任务：子进程命令，`try_wait` 非阻塞推进；DDL 到期杀进程树。
///
/// 输出只保留尾部（≤ `MAX_PAYLOAD`），完成结果 `exit=<code>\n` + 输出尾部。
struct JobTask {
    child: Option<ShellChild>,
    sink: Arc<OutputSink>,
}

impl JobTask {
    /// 杀掉进程树并收割（幂等）。
    fn kill_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            kill_process_tree(&mut child);
        }
    }
}

impl Drop for JobTask {
    fn drop(&mut self) {
        // 任务被运行时丢弃（DDL/取消）时的兜底：不留孤儿进程。
        self.kill_child();
    }
}

impl TaskHandler for JobTask {
    fn poll(&mut self, ctx: &mut TaskContext<'_>) -> TaskPoll {
        if let Some(child) = self.child.as_mut() {
            match child.child.try_wait() {
                Ok(Some(status)) => {
                    let code = status.code().unwrap_or(-1);
                    self.child = None; // try_wait 已收割，仅放弃句柄。
                    // 先有界 join 读线程再取缓冲；未收全必标 [[truncated]]。
                    let (body, truncated) =
                        finish_output(&self.sink, 2, Duration::from_millis(PUMP_GRACE_MS));
                    return TaskPoll::Done(assemble_bounded(
                        &format!("exit={code}\n"),
                        &body,
                        truncated,
                        None,
                        MAX_PAYLOAD,
                    ));
                }
                Ok(None) => {}
                Err(error) => {
                    self.kill_child();
                    return TaskPoll::Failed(CommandError::new(
                        ErrorCode::Internal,
                        format!("pc.job 等待命令失败：{error}"),
                    ));
                }
            }
        }
        if ctx.is_expired() {
            self.kill_child();
            return TaskPoll::Failed(CommandError::new(
                ErrorCode::Timeout,
                "pc.job 超过 DDL：命令进程已被终止",
            ));
        }
        TaskPoll::Pending {
            wake_after_ms: JOB_POLL_MS,
        }
    }
}

/// `pc.exec` 任务：跨平台 shell 执行，stdout+stderr 合并输出。
///
/// 行为与 `pc.job` 同构（协作式 poll + `try_wait`），因此一次 `pc.exec`
/// 不会再阻塞 Worker 帧循环（B4.2/P3）。两档超时：
///
/// - 任务 DDL（`ctx.is_expired()`）→ 杀进程树并 `Failed(Timeout)`；
/// - 内部上限（`SEKAI_PC_EXEC_MS`，默认 10s）→ 杀进程树，但保留已收输出
///   并追加 `[[timeout after Nms]]` 标记（与"工具时代"的 pc.exec 语义一致）。
struct ExecTask {
    child: Option<ShellChild>,
    sink: Arc<OutputSink>,
    started: Instant,
    timeout_ms: u64,
}

impl ExecTask {
    /// 杀掉进程树并收割（幂等）。
    fn kill_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            kill_process_tree(&mut child);
        }
    }

    /// 收尾组装：等读线程（有界）→ 取缓冲 → `exit=<code>` + 输出。
    fn finish(&self, code: i32, timed_out_ms: Option<u64>) -> Vec<u8> {
        let (body, truncated) = finish_output(&self.sink, 2, Duration::from_millis(PUMP_GRACE_MS));
        assemble_bounded(
            &format!("exit={code}\n"),
            &body,
            truncated,
            timed_out_ms,
            MAX_PAYLOAD,
        )
    }
}

impl Drop for ExecTask {
    fn drop(&mut self) {
        // 运行时 DDL 到期/取消会直接丢弃任务；Drop 必须杀整棵进程树。
        self.kill_child();
    }
}

impl TaskHandler for ExecTask {
    fn poll(&mut self, ctx: &mut TaskContext<'_>) -> TaskPoll {
        if let Some(child) = self.child.as_mut() {
            match child.child.try_wait() {
                Ok(Some(status)) => {
                    let code = status.code().unwrap_or(-1);
                    self.child = None; // try_wait 已收割，仅放弃句柄。
                    return TaskPoll::Done(self.finish(code, None));
                }
                Ok(None) => {}
                Err(error) => {
                    self.kill_child();
                    return TaskPoll::Failed(CommandError::new(
                        ErrorCode::Internal,
                        format!("pc.exec 等待命令失败：{error}"),
                    ));
                }
            }
        }
        // 内部超时：杀树，但保留已收输出 + 超时标记（旧工具语义）。
        if self.started.elapsed() >= Duration::from_millis(self.timeout_ms) {
            self.kill_child();
            return TaskPoll::Done(self.finish(-1, Some(self.timeout_ms)));
        }
        // 任务 DDL 到期：杀树并上报 Timeout（运行时也会在 poll 之间检查）。
        if ctx.is_expired() {
            self.kill_child();
            return TaskPoll::Failed(CommandError::from(ErrorCode::Timeout));
        }
        TaskPoll::Pending {
            wake_after_ms: JOB_POLL_MS,
        }
    }
}

/// `pc.ask` 任务：经 prompt 通道取 LLM 回答；阻塞 ask 在独立线程，poll 只收结果。
///
/// 任务被丢弃或 DDL 到期时通过 `cancelled` 标志让工作线程尽快退出——
/// 只丢弃接收端不足以结束阻塞中的 socket / condvar 等待（P8）。
struct AskTask {
    receiver: mpsc::Receiver<Result<String, PromptError>>,
    started: Instant,
    timeout_ms: u64,
    cancelled: Arc<AtomicBool>,
}

impl AskTask {
    /// 通知工作线程放弃等待（幂等）。
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Drop for AskTask {
    fn drop(&mut self) {
        // 运行时因 DDL/取消丢弃任务时（不会再 poll）也要唤醒工作线程。
        self.cancel();
    }
}

impl TaskHandler for AskTask {
    fn poll(&mut self, ctx: &mut TaskContext<'_>) -> TaskPoll {
        // DDL 兜底（运行时本身也会在 poll 之间做 DDL 检查）。
        if ctx.is_expired() {
            self.cancel();
            return TaskPoll::Failed(CommandError::from(ErrorCode::Timeout));
        }
        // 内部硬超时（通道自身也有同预算超时，这里是任务侧兜底）。
        if self.started.elapsed() >= Duration::from_millis(self.timeout_ms) {
            self.cancel();
            return TaskPoll::Failed(CommandError::new(
                ErrorCode::Timeout,
                format!("pc.ask 等待回答超过内部上限（{}ms）", self.timeout_ms),
            ));
        }
        match self.receiver.try_recv() {
            Ok(Ok(answer)) => TaskPoll::Done(assemble_bounded(
                "",
                answer.as_bytes(),
                false,
                None,
                MAX_PAYLOAD,
            )),
            Ok(Err(error)) => TaskPoll::Failed(prompt_error_to_command(error)),
            Err(mpsc::TryRecvError::Empty) => TaskPoll::Pending {
                wake_after_ms: ASK_POLL_MS,
            },
            Err(mpsc::TryRecvError::Disconnected) => TaskPoll::Failed(CommandError::new(
                ErrorCode::Internal,
                "pc.ask 内部通道异常关闭（工作线程未返回结果）",
            )),
        }
    }
}

/// 通道错误 → 命令错误：`timeout` → Timeout，其余 → InvalidArgument；
/// 消息保留原始 code/message 并带 `--llm` 可操作提示。
fn prompt_error_to_command(error: PromptError) -> CommandError {
    if error.code == "timeout" {
        CommandError::new(
            ErrorCode::Timeout,
            format!(
                "pc.ask 等待回答超时：{}（可检查 Router prompt 通道或 DSH 插件是否可达）",
                error.message
            ),
        )
    } else {
        CommandError::new(
            ErrorCode::InvalidArgument,
            format!(
                "pc.ask 通道失败（{}）：{}（用 --llm router|dsh 启用 prompt 通道后重试）",
                error.code, error.message
            ),
        )
    }
}

// ---------------------------------------------------------------------------
// DSH 工具桥（dsh.call / dsh.tools）
// ---------------------------------------------------------------------------

/// `dsh.tools` 清单的等待上限：首次调用可能触发 bridge agent 创建，给 15s；
/// 不复用 `dsh.call` 的 300s，避免挂起的清单长期占用在途 Task。
const DSH_TOOLS_LIST_TIMEOUT_MS: u64 = 15_000;

/// `dsh.call` 的单次调用预算（env `SEKAI_DSH_TOOL_MS`，1000..=600000，
/// 默认 300000）。
fn dsh_tool_timeout_ms() -> u64 {
    env_clamped_ms("SEKAI_DSH_TOOL_MS", 300_000, 1_000, 600_000)
}

/// 解析 `dsh.call` 的 JSON 参数：工具名、arguments（缺省 `{}`）与预算。
///
/// 线上形状：`{"tool":"<name>","arguments":<任意 JSON>,"timeout_ms":<可选>}`。
/// `timeout_ms` 显式给出时钳制到 1000..=600000；缺省取 [`dsh_tool_timeout_ms`]。
fn parse_dsh_call_args(args: &[u8]) -> Result<(String, Json, u64), CommandError> {
    let text = core::str::from_utf8(args).map_err(|_| {
        CommandError::new(ErrorCode::InvalidArgument, "dsh.call 参数必须是 UTF-8 文本")
    })?;
    let text = text.trim();
    if text.is_empty() {
        return Err(CommandError::new(
            ErrorCode::InvalidArgument,
            "dsh.call 参数为空：应提供 JSON 对象（tool 必填，arguments 可选）",
        ));
    }
    let value = Json::parse(text).map_err(|error| {
        CommandError::new(
            ErrorCode::InvalidArgument,
            format!("dsh.call 参数不是合法 JSON：{error}"),
        )
    })?;
    if value.as_object().is_none() {
        return Err(CommandError::new(
            ErrorCode::InvalidArgument,
            "dsh.call 参数必须是 JSON 对象（形如 tool + arguments）",
        ));
    }
    let tool = value
        .get("tool")
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            CommandError::new(
                ErrorCode::InvalidArgument,
                "dsh.call 缺少 tool：应为非空字符串（如 read）",
            )
        })?;
    let arguments = value
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| Json::Object(Vec::new()));
    let timeout_ms = match value.get("timeout_ms") {
        Some(raw) => raw
            .as_u64()
            .ok_or_else(|| {
                CommandError::new(
                    ErrorCode::InvalidArgument,
                    "dsh.call 的 timeout_ms 必须是非负整数（毫秒）",
                )
            })?
            .clamp(1_000, 600_000),
        None => dsh_tool_timeout_ms(),
    };
    Ok((String::from(tool), arguments, timeout_ms))
}

/// 从 `dsh_tool` 成功结果取展示文本：优先 `result.text`，其次
/// `result.value` 的紧凑 JSON，最后整个 `result`。
fn dsh_result_text(result: &Json) -> String {
    if let Some(text) = result.get("text").and_then(Json::as_str) {
        return String::from(text);
    }
    if let Some(value) = result.get("value") {
        return value.to_compact_string();
    }
    result.to_compact_string()
}

/// 成功结果 → 有界输出（≤ [`MAX_PAYLOAD`]，按字符边界截断并追加
/// `[[truncated]]`）。对端已标 `truncated=true` 时同样补标记。
fn dsh_result_bytes(result: &Json) -> Vec<u8> {
    let truncated = result
        .get("truncated")
        .and_then(Json::as_bool)
        .unwrap_or(false);
    assemble_bounded(
        "",
        dsh_result_text(result).as_bytes(),
        truncated,
        None,
        MAX_PAYLOAD,
    )
}

/// `dsh.tools` 成功结果 → 每行 `name — 描述` 的清单文本。
///
/// DSH 插件契约是 `result.tools: [{name, description}]`（另带 `count`）；
/// 这里宽松兼容对象映射形态（`{"read":"读文件"}`）与字符串项，便于对端演进。
fn format_tools_listing(result: &Json) -> String {
    let tools = result.get("tools");
    if let Some(items) = tools.and_then(Json::as_array) {
        let lines: Vec<String> = items.iter().map(format_tool_item).collect();
        return lines.join("\n");
    }
    if let Some(entries) = tools.and_then(Json::as_object) {
        let lines: Vec<String> = entries
            .iter()
            .map(|(name, value)| {
                let description = value
                    .as_str()
                    .or_else(|| value.get("description").and_then(Json::as_str))
                    .unwrap_or("");
                tool_line(name, description)
            })
            .collect();
        return lines.join("\n");
    }
    // 未知形态：原样紧凑 JSON，便于排障（不丢信息）。
    result.to_compact_string()
}

/// 清单里的一项：对象取 `name`/`description`，字符串项按工具名处理。
fn format_tool_item(item: &Json) -> String {
    let (name, description) = match item {
        Json::String(name) => (name.as_str(), ""),
        _ => (
            item.get("name").and_then(Json::as_str).unwrap_or(""),
            item.get("description").and_then(Json::as_str).unwrap_or(""),
        ),
    };
    tool_line(name, description)
}

/// 一行清单：`name — 描述`（描述取首行、最多 200 字符；空描述只留名字）。
fn tool_line(name: &str, description: &str) -> String {
    let summary: String = description
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(200)
        .collect();
    if summary.is_empty() {
        String::from(name)
    } else {
        format!("{name} — {summary}")
    }
}

/// DSH 错误码 → 命令错误码（映射见 [`agent_registries_for_inputs_with_dsh_tools`]）。
fn dsh_error_to_command(task: &str, error: PromptError) -> CommandError {
    let code = match error.code.as_str() {
        "timeout" | "cancelled" => ErrorCode::Timeout,
        "invalid_arguments" => ErrorCode::InvalidArgument,
        "disabled" | "no_agent" | "unavailable" => ErrorCode::Unsupported,
        _ => ErrorCode::Internal,
    };
    CommandError::new(
        code,
        format!("{task} 失败（{}）：{}", error.code, error.message),
    )
}

/// `dsh.call` 任务：阻塞的工具调用在工作线程，poll 非阻塞收结果。
///
/// 与 [`AskTask`] 同构：任务 DDL 到期/Drop 时置取消标志，让工作线程尽快退出
/// （只丢弃接收端不足以结束阻塞中的 JSONL 等待），并由通道发 `dsh_cancel`。
struct DshCallTask {
    receiver: mpsc::Receiver<Result<Json, PromptError>>,
    started: Instant,
    timeout_ms: u64,
    cancelled: Arc<AtomicBool>,
}

impl DshCallTask {
    /// 通知工作线程放弃等待（幂等）。
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Drop for DshCallTask {
    fn drop(&mut self) {
        // 运行时因 DDL/取消丢弃任务时（不会再 poll）也要唤醒工作线程。
        self.cancel();
    }
}

impl TaskHandler for DshCallTask {
    fn poll(&mut self, ctx: &mut TaskContext<'_>) -> TaskPoll {
        if ctx.is_expired() {
            self.cancel();
            return TaskPoll::Failed(CommandError::from(ErrorCode::Timeout));
        }
        if self.started.elapsed() >= Duration::from_millis(self.timeout_ms) {
            self.cancel();
            return TaskPoll::Failed(CommandError::new(
                ErrorCode::Timeout,
                format!(
                    "dsh.call 等待 DSH 工具结果超过内部上限（{}ms）",
                    self.timeout_ms
                ),
            ));
        }
        match self.receiver.try_recv() {
            Ok(Ok(result)) => {
                if result
                    .get("is_error")
                    .and_then(Json::as_bool)
                    .unwrap_or(false)
                {
                    TaskPoll::Failed(CommandError::new(
                        ErrorCode::Internal,
                        format!("dsh.call 工具执行失败：{}", dsh_result_text(&result)),
                    ))
                } else {
                    TaskPoll::Done(dsh_result_bytes(&result))
                }
            }
            Ok(Err(error)) => TaskPoll::Failed(dsh_error_to_command("dsh.call", error)),
            Err(mpsc::TryRecvError::Empty) => TaskPoll::Pending {
                wake_after_ms: ASK_POLL_MS,
            },
            Err(mpsc::TryRecvError::Disconnected) => TaskPoll::Failed(CommandError::new(
                ErrorCode::Internal,
                "dsh.call 内部通道异常关闭（工作线程未返回结果）",
            )),
        }
    }
}

/// `dsh.tools` 任务：列出 DSH 工具面，poll 非阻塞（与 [`DshCallTask`] 同构）。
struct DshToolsTask {
    receiver: mpsc::Receiver<Result<Json, PromptError>>,
    started: Instant,
    timeout_ms: u64,
    cancelled: Arc<AtomicBool>,
}

impl DshToolsTask {
    /// 通知工作线程放弃等待（幂等）。
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Drop for DshToolsTask {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl TaskHandler for DshToolsTask {
    fn poll(&mut self, ctx: &mut TaskContext<'_>) -> TaskPoll {
        if ctx.is_expired() {
            self.cancel();
            return TaskPoll::Failed(CommandError::from(ErrorCode::Timeout));
        }
        if self.started.elapsed() >= Duration::from_millis(self.timeout_ms) {
            self.cancel();
            return TaskPoll::Failed(CommandError::new(
                ErrorCode::Timeout,
                format!(
                    "dsh.tools 等待 DSH 工具清单超过内部上限（{}ms）",
                    self.timeout_ms
                ),
            ));
        }
        match self.receiver.try_recv() {
            Ok(Ok(result)) => TaskPoll::Done(assemble_bounded(
                "",
                format_tools_listing(&result).as_bytes(),
                false,
                None,
                MAX_PAYLOAD,
            )),
            Ok(Err(error)) => TaskPoll::Failed(dsh_error_to_command("dsh.tools", error)),
            Err(mpsc::TryRecvError::Empty) => TaskPoll::Pending {
                wake_after_ms: ASK_POLL_MS,
            },
            Err(mpsc::TryRecvError::Disconnected) => TaskPoll::Failed(CommandError::new(
                ErrorCode::Internal,
                "dsh.tools 内部通道异常关闭（工作线程未返回结果）",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sekai::sekai_tool::{ToolContext, ToolRegistry};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU64;

    /// 任务工厂应返回 Err（Box<dyn TaskHandler> 无 Debug，不能 unwrap_err）。
    fn expect_factory_err(result: Result<Box<dyn TaskHandler>, CommandError>) -> CommandError {
        match result {
            Ok(_) => panic!("任务工厂应返回 Err"),
            Err(error) => error,
        }
    }

    fn call_tool(registry: &mut ToolRegistry, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
        let tool = registry
            .get_mut(name)
            .ok_or_else(|| format!("工具 {name} 未注册"))?;
        let workers = sekai::sekai_device_list::DeviceList::new();
        let mut context = ToolContext {
            args,
            now_mono_ms: 0,
            now_unix_ms: Some(0),
            workers: &workers,
        };
        tool.call(&mut context).map_err(|error| error.to_string())
    }

    /// 测试专用临时目录（`std::env::temp_dir` + 唯一子目录；Drop 自清）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "sekai-worker-test-{tag}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("创建临时目录失败");
            TempDir(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 假 prompt 通道：立即返回预置结果。
    struct FakeTransport {
        answer: Result<String, PromptError>,
    }

    impl PromptTransport for FakeTransport {
        fn ask(&self, _prompt: &str) -> Result<String, PromptError> {
            self.answer.clone()
        }
    }

    /// 可取消的假通道：模拟最长 30s 的阻塞 ask，记录是否观察到取消、
    /// 工作线程是否已退出（验证 AskTask 的取消链路，P8）。
    struct CancellableTransport {
        started: Arc<AtomicBool>,
        cancelled_seen: Arc<AtomicBool>,
        finished: Arc<AtomicBool>,
    }

    impl PromptTransport for CancellableTransport {
        fn ask(&self, _prompt: &str) -> Result<String, PromptError> {
            Err(PromptError::new("internal", "测试通道应走 ask_cancellable"))
        }

        fn ask_cancellable(
            &self,
            _prompt: &str,
            cancelled: &AtomicBool,
        ) -> Result<String, PromptError> {
            self.started.store(true, Ordering::Relaxed);
            let deadline = Instant::now() + Duration::from_secs(30);
            while !cancelled.load(Ordering::Relaxed) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let seen = cancelled.load(Ordering::Relaxed);
            self.cancelled_seen.store(seen, Ordering::Relaxed);
            self.finished.store(true, Ordering::Relaxed);
            Err(PromptError::new(
                if seen { "cancelled" } else { "timeout" },
                "测试通道",
            ))
        }
    }

    // ---- 系统时钟（回归） ----

    #[test]
    fn system_clock_is_monotonic_and_calibratable() {
        let clock = SystemClock::new();
        let first = clock.monotonic_ms();
        assert!(clock.unix_ms().is_some());
        clock.calibrate_unix_ms(1_700_000_000_000);
        let calibrated = clock.unix_ms().unwrap();
        assert!(
            (1_700_000_000_000..=1_700_000_000_120).contains(&calibrated),
            "校准后墙上时间应接近校准值：{calibrated}"
        );
        assert!(clock.monotonic_ms() >= first);
    }

    // ---- agent 能力注册 ----

    #[test]
    fn agent_registries_register_pc_tools_and_tasks() {
        let (tasks, tools) = agent_registries(None).unwrap();
        // pc.exec 已从 Tool 迁到 Task（B4.2/P3）：名字不变，Hello 里必须出
        // 现在 tasks 列表，Router 按名字自动路由。
        for name in ["echo", "sleep", "pc.exec", "pc.job", "pc.ask"] {
            assert!(tasks.contains(name), "缺少任务 {name}");
        }
        for name in ["pc.read", "pc.write", "pc.ls", "pc.info"] {
            assert!(tools.contains(name), "缺少工具 {name}");
        }
        assert!(
            !tools.contains("pc.exec"),
            "pc.exec 不应再注册为工具（会阻塞帧循环）"
        );
        // 默认不注册 gpio。
        for name in sekai_gpio::GPIO_TOOL_NAMES {
            assert!(!tools.contains(name), "默认不应注册 {name}");
        }
    }

    #[test]
    fn agent_registries_for_inputs_injects_gpio_levels() {
        // P12：`--gpio-inputs IO4=1` 的 capability 侧入口（旧入口委托空切片）。
        let (_, mut tools) = agent_registries_for_inputs(
            None,
            LlmMode::Off,
            Some(ChipFamily::Esp32),
            &[(PinId::io(4), Level::High)],
        )
        .unwrap();
        call_tool(&mut tools, "gpio.config", b"IO4 in").unwrap();
        let out = call_tool(&mut tools, "gpio.read", b"IO4").unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("level=1"), "注入高电平后应读到 1：{text}");

        // gpio 未启用时忽略输入；空输入等价于旧 `agent_registries_for`。
        let (_, tools) =
            agent_registries_for_inputs(None, LlmMode::Off, None, &[(PinId::io(4), Level::High)])
                .unwrap();
        assert!(!tools.contains("gpio.read"));
        let (_, mut tools) =
            agent_registries_for_inputs(None, LlmMode::Off, Some(ChipFamily::Esp32), &[]).unwrap();
        call_tool(&mut tools, "gpio.config", b"IO4 in").unwrap();
        let out = call_tool(&mut tools, "gpio.read", b"IO4").unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("level=0"), "未注入时应读到默认低电平：{text}");
    }

    #[test]
    fn pc_info_reports_all_fields() {
        let (_, mut tools) = agent_registries(None).unwrap();
        let out = call_tool(&mut tools, "pc.info", b"").unwrap();
        let text = String::from_utf8(out).unwrap();
        for prefix in ["os=", "host=", "cwd=", "pid=", "llm=", "gpio="] {
            assert!(text.contains(prefix), "缺少字段 {prefix}：{text}");
        }
        assert!(
            text.contains(&format!("os={}\n", std::env::consts::OS)),
            "{text}"
        );
        assert!(text.contains("host="), "{text}");
        assert!(text.contains("llm=off\n"), "{text}");
        assert!(text.contains("gpio=none\n"), "{text}");

        // 模式标签与 gpio opt-in 走 agent_registries_for。
        let (_, mut tools) =
            agent_registries_for(None, LlmMode::Dsh, Some(ChipFamily::Esp32)).unwrap();
        let out = call_tool(&mut tools, "pc.info", b"").unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("llm=dsh\n"), "{text}");
        assert!(text.contains("gpio=esp32\n"), "{text}");
        for name in sekai_gpio::GPIO_TOOL_NAMES {
            assert!(tools.contains(name), "缺少 gpio 工具 {name}");
        }
    }

    // ---- pc.write / pc.read 往返 ----

    #[test]
    fn pc_write_then_read_roundtrip() {
        let dir = TempDir::new("rw");
        let file = dir.join("hello.txt");
        let path = file.to_string_lossy().into_owned();
        let content = "第一行\nsecond line\n";
        let (_, mut tools) = agent_registries(None).unwrap();

        let out = call_tool(
            &mut tools,
            "pc.write",
            format!("{path}\n{content}").as_bytes(),
        )
        .unwrap();
        assert_eq!(out, format!("written={}", content.len()).into_bytes());

        let out = call_tool(&mut tools, "pc.read", format!("{path}\n").as_bytes()).unwrap();
        assert_eq!(out, content.as_bytes());

        // 路径为空 / 文件不存在 → InvalidArgument（中文消息）。
        let error = call_tool(&mut tools, "pc.read", b"\nbody").unwrap_err();
        assert!(error.contains("路径为空"), "{error}");
        let missing = dir.join("no-such-file");
        let error = call_tool(
            &mut tools,
            "pc.read",
            format!("{}\n", missing.to_string_lossy()).as_bytes(),
        )
        .unwrap_err();
        assert!(error.contains("pc.read"), "{error}");
    }

    #[test]
    fn pc_write_rejects_empty_path_and_missing_parent() {
        let (_, mut tools) = agent_registries(None).unwrap();
        let error = call_tool(&mut tools, "pc.write", b"\ncontent").unwrap_err();
        assert!(error.contains("路径为空"), "{error}");

        // 不建父目录。
        let nested = std::env::temp_dir()
            .join("sekai-worker-test-missing-parent")
            .join("x.txt");
        let error = call_tool(
            &mut tools,
            "pc.write",
            format!("{}\n", nested.to_string_lossy()).as_bytes(),
        )
        .unwrap_err();
        assert!(error.contains("pc.write"), "{error}");
        assert!(!nested.exists());
    }

    #[test]
    fn pc_read_truncates_at_4000_bytes() {
        let dir = TempDir::new("big");
        let file = dir.join("big.txt");
        std::fs::write(&file, vec![b'x'; 5_000]).unwrap();
        let (_, mut tools) = agent_registries(None).unwrap();
        let out = call_tool(
            &mut tools,
            "pc.read",
            format!("{}\n", file.to_string_lossy()).as_bytes(),
        )
        .unwrap();
        assert!(
            out.len() <= MAX_READ_BYTES + 1 + MARKER_TRUNCATED.len(),
            "{}",
            out.len()
        );
        assert!(
            out.ends_with(MARKER_TRUNCATED.as_bytes()),
            "{:?}",
            String::from_utf8_lossy(&out)
        );
        assert_eq!(&out[..MAX_READ_BYTES], &vec![b'x'; MAX_READ_BYTES][..]);
    }

    #[test]
    fn pc_read_exact_limit_is_not_marked_truncated() {
        // 恰好 MAX_READ_BYTES 字节：内容完整，不应误标 [[truncated]]。
        let dir = TempDir::new("exact");
        let file = dir.join("exact.txt");
        std::fs::write(&file, vec![b'y'; MAX_READ_BYTES]).unwrap();
        let (_, mut tools) = agent_registries(None).unwrap();
        let out = call_tool(
            &mut tools,
            "pc.read",
            format!("{}\n", file.to_string_lossy()).as_bytes(),
        )
        .unwrap();
        assert_eq!(out.len(), MAX_READ_BYTES);
        assert!(!out.ends_with(MARKER_TRUNCATED.as_bytes()));
    }

    #[test]
    fn pc_read_is_bounded_by_metadata_not_whole_file() {
        // B4.6/P6：先 metadata.len() 判定，再 take(N) 读；稀疏大文件不允许
        // 整文件进内存（这里用 8 MiB 稀疏文件，读取量应仍为上限附近）。
        let dir = TempDir::new("sparse");
        let file = dir.join("sparse.bin");
        let handle = std::fs::File::create(&file).unwrap();
        handle.set_len(8 * 1024 * 1024).unwrap();
        drop(handle);
        let (_, mut tools) = agent_registries(None).unwrap();
        let out = call_tool(
            &mut tools,
            "pc.read",
            format!("{}\n", file.to_string_lossy()).as_bytes(),
        )
        .unwrap();
        assert!(
            out.len() <= MAX_READ_BYTES + 1 + MARKER_TRUNCATED.len(),
            "读取未按上限截断：{}",
            out.len()
        );
        assert!(
            out.ends_with(MARKER_TRUNCATED.as_bytes()),
            "{:?}",
            String::from_utf8_lossy(&out)
        );
    }

    #[test]
    fn pc_read_output_is_utf8_lossy_and_bounded_at_char_boundary() {
        let dir = TempDir::new("read-utf8");
        let (_, mut tools) = agent_registries(None).unwrap();

        // 非法 UTF-8：结果必须是合法 UTF-8（U+FFFD 替换）。
        let bad = dir.join("bad.bin");
        std::fs::write(&bad, [0xFF, 0xFE, b'h', b'i', b'\n']).unwrap();
        let out = call_tool(
            &mut tools,
            "pc.read",
            format!("{}\n", bad.to_string_lossy()).as_bytes(),
        )
        .unwrap();
        let text = String::from_utf8(out).expect("pc.read 结果必须是合法 UTF-8");
        assert!(text.contains('\u{FFFD}'), "{text:?}");
        assert!(text.contains("hi"), "{text}");

        // 多字节字符跨上限：按字符边界截断，输出仍是合法 UTF-8。
        let wide = dir.join("wide.txt");
        std::fs::write(&wide, "世".repeat(2_000)).unwrap(); // 6000 字节
        let out = call_tool(
            &mut tools,
            "pc.read",
            format!("{}\n", wide.to_string_lossy()).as_bytes(),
        )
        .unwrap();
        let text = String::from_utf8(out).expect("按字符边界截断后仍应是合法 UTF-8");
        assert!(text.len() <= MAX_READ_BYTES + 1 + MARKER_TRUNCATED.len());
        assert!(text.ends_with(MARKER_TRUNCATED), "{text:?}");
    }

    // ---- pc.ls ----

    #[test]
    fn pc_ls_lists_tempdir_sorted() {
        let dir = TempDir::new("ls");
        std::fs::write(dir.join("b.txt"), b"1").unwrap();
        std::fs::write(dir.join("a.txt"), b"1").unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        let (_, mut tools) = agent_registries(None).unwrap();

        let out = call_tool(
            &mut tools,
            "pc.ls",
            format!("{}\n", dir.path().to_string_lossy()).as_bytes(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines, vec!["f a.txt", "f b.txt", "d sub"], "{text}");

        // 不存在的目录。
        let error = call_tool(
            &mut tools,
            "pc.ls",
            format!("{}\n", dir.join("nope").to_string_lossy()).as_bytes(),
        )
        .unwrap_err();
        assert!(error.contains("pc.ls"), "{error}");
    }

    #[test]
    fn pc_ls_caps_at_200_lines() {
        let dir = TempDir::new("many");
        for index in 0..(MAX_LS_LINES + 5) {
            std::fs::write(dir.join(&format!("f{index:03}.txt")), b"1").unwrap();
        }
        let (_, mut tools) = agent_registries(None).unwrap();
        let out = call_tool(
            &mut tools,
            "pc.ls",
            format!("{}\n", dir.path().to_string_lossy()).as_bytes(),
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), MAX_LS_LINES + 1, "{text}");
        assert_eq!(lines[0], "f f000.txt");
        assert_eq!(lines[MAX_LS_LINES - 1], "f f199.txt");
        assert_eq!(lines[MAX_LS_LINES], MARKER_TRUNCATED);
    }

    #[test]
    fn pc_ls_respects_byte_budget() {
        // B4.5/P5：行数没超但字节数超时也必须截断，结果不能突破
        // MAX_LS_BYTES（给 4096 字节 V1 帧留余量）。
        let dir = TempDir::new("ls-bytes");
        let long_name = "n".repeat(60);
        for index in 0..120 {
            let name = format!("{long_name}{index:03}");
            std::fs::write(dir.join(&name), b"1").unwrap();
        }
        let (_, mut tools) = agent_registries(None).unwrap();
        let out = call_tool(
            &mut tools,
            "pc.ls",
            format!("{}\n", dir.path().to_string_lossy()).as_bytes(),
        )
        .unwrap();
        assert!(out.len() <= MAX_LS_BYTES, "字节预算超限：{}", out.len());
        assert!(out.len() <= MAX_PAYLOAD, "{}", out.len());
        let text = String::from_utf8(out).expect("pc.ls 输出必须是 UTF-8");
        let lines: Vec<&str> = text.lines().collect();
        assert!(!lines.is_empty());
        assert_eq!(*lines.last().unwrap(), MARKER_TRUNCATED, "{text}");
        assert!(lines.len() < 121, "应因字节预算提前截断：{}", lines.len());
        // 行数也仍受 200 上限约束。
        assert!(lines.len() <= MAX_LS_LINES + 1, "{}", lines.len());
    }

    // ---- pc.exec（Task：非阻塞 poll + 进程树/输出/编码） ----

    #[test]
    fn pc_exec_task_runs_echo_and_reports_exit_code() {
        let (tasks, _) = agent_registries(None).unwrap();
        let factory = tasks.get("pc.exec").unwrap();
        let mut handler = factory(b"  echo hello-sekai  ").unwrap();
        match drive_task(handler.as_mut(), 20_000) {
            TaskPoll::Done(payload) => {
                let text = String::from_utf8(payload).expect("pc.exec 输出必须是 UTF-8");
                assert!(text.starts_with("exit=0\n"), "{text}");
                assert!(text.contains("hello-sekai"), "{text}");
            }
            other => panic!("pc.exec 应立即完成：{other:?}"),
        }

        // 非零退出码。
        let command = if cfg!(windows) { "exit /B 3" } else { "exit 3" };
        let mut handler = factory(command.as_bytes()).unwrap();
        match drive_task(handler.as_mut(), 20_000) {
            TaskPoll::Done(payload) => {
                let text = String::from_utf8(payload).unwrap();
                assert!(text.starts_with("exit=3\n"), "{text}");
            }
            other => panic!("pc.exec 应正常完成：{other:?}"),
        }
    }

    #[test]
    fn pc_exec_rejects_empty_command() {
        let (tasks, _) = agent_registries(None).unwrap();
        let factory = tasks.get("pc.exec").unwrap();
        let error = expect_factory_err(factory(b"   "));
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        assert!(error.message.contains("pc.exec"), "{}", error.message);
    }

    #[test]
    fn pc_exec_truncates_big_output() {
        let dir = TempDir::new("bigout");
        let file = dir.join("big.bin");
        std::fs::write(&file, vec![b'a'; 8_192]).unwrap();
        let command = if cfg!(windows) {
            format!("type {}", file.to_string_lossy())
        } else {
            format!("cat {}", file.to_string_lossy())
        };
        let (tasks, _) = agent_registries(None).unwrap();
        let factory = tasks.get("pc.exec").unwrap();
        let mut handler = factory(command.as_bytes()).unwrap();
        match drive_task(handler.as_mut(), 20_000) {
            TaskPoll::Done(payload) => {
                assert!(payload.len() <= MAX_PAYLOAD, "{}", payload.len());
                let text = String::from_utf8(payload).expect("输出必须是 UTF-8");
                assert!(text.starts_with("exit=0\n"), "{text}");
                assert!(text.contains(MARKER_TRUNCATED), "{text}");
            }
            other => panic!("pc.exec 应正常完成：{other:?}"),
        }
    }

    #[test]
    fn pc_exec_keeps_tail_output() {
        // P4/B4.4：进程退出前的尾部输出必须收全（先 join 读线程再 take）。
        let command = if cfg!(windows) {
            "echo head-marker & powershell -NoProfile -Command Start-Sleep 1 & echo tail-marker"
        } else {
            "echo head-marker; sleep 0.3; echo tail-marker"
        };
        let (tasks, _) = agent_registries(None).unwrap();
        let factory = tasks.get("pc.exec").unwrap();
        let mut handler = factory(command.as_bytes()).unwrap();
        match drive_task(handler.as_mut(), 20_000) {
            TaskPoll::Done(payload) => {
                let text = String::from_utf8(payload).expect("输出必须是 UTF-8");
                assert!(text.starts_with("exit=0\n"), "{text}");
                assert!(text.contains("head-marker"), "头部输出丢失：{text}");
                assert!(text.contains("tail-marker"), "尾部输出丢失：{text}");
            }
            other => panic!("pc.exec 应正常完成：{other:?}"),
        }
    }

    #[test]
    fn pc_exec_output_is_utf8_lossy() {
        // B4.7/P7：结果必须是合法 UTF-8（非法字节替换为 U+FFFD）。
        // 命令直接向 stdout 写原始字节（powershell `OpenStandardOutput().Write` /
        // POSIX `printf`），避免依赖 `type` 的文本/BOM 处理。
        let command = if cfg!(windows) {
            "powershell -NoProfile -Command [Console]::OpenStandardOutput().Write([byte[]](255,65,66,10),0,4)"
        } else {
            "printf '\\377AB\\n'"
        };
        let (tasks, _) = agent_registries(None).unwrap();
        let factory = tasks.get("pc.exec").unwrap();
        let mut handler = factory(command.as_bytes()).unwrap();
        match drive_task(handler.as_mut(), 20_000) {
            TaskPoll::Done(payload) => {
                let text = String::from_utf8(payload).expect("输出必须可解码为 UTF-8");
                assert!(text.starts_with("exit=0\n"), "{text}");
                assert!(
                    text.contains('\u{FFFD}'),
                    "非法字节未替换为 U+FFFD：{text:?}"
                );
                assert!(text.contains("AB"), "{text}");
            }
            other => panic!("pc.exec 应正常完成：{other:?}"),
        }
    }

    #[test]
    fn finish_output_marks_truncated_when_pumps_incomplete() {
        // B4.4/P4：泵线程未全部 join 时，take() 之后才到的尾部输出不能静默
        // 丢失——必须打 [[truncated]] 标记。
        let sink = OutputSink::new(1024, false);
        sink.push(b"tail-bytes");
        sink.close_pump(); // 两个泵只结束一个
        let (body, truncated) = finish_output(&sink, 2, Duration::from_millis(20));
        assert_eq!(body, b"tail-bytes");
        assert!(truncated, "泵未全部 join 时必须标记 truncated");

        // 两个泵都结束：输出收全，不标截断。
        let sink = OutputSink::new(1024, false);
        sink.push(b"tail-bytes");
        sink.close_pump();
        sink.close_pump();
        let (body, truncated) = finish_output(&sink, 2, Duration::from_millis(20));
        assert_eq!(body, b"tail-bytes");
        assert!(!truncated, "输出收全时不应标 truncated");
    }

    // ---- 进程树（B4.3/P1） ----

    /// 孙进程探针：构造一条「shell → 长跑孙进程」的命令树，并能验证孙进程
    /// Windows records the PID of the system PowerShell process.
    #[cfg(windows)]
    struct TreeProbe {
        _dir: TempDir,
        pid_file: PathBuf,
    }

    #[cfg(windows)]
    impl TreeProbe {
        fn new(tag: &str) -> Self {
            let dir = TempDir::new(tag);
            let pid_file = dir.join("child.pid");
            Self {
                _dir: dir,
                pid_file,
            }
        }

        fn command(&self) -> String {
            let pid_file = self.pid_file.to_string_lossy().replace('\'', "''");
            format!(
                "powershell.exe -NoProfile -NonInteractive -Command \"[IO.File]::WriteAllText('{pid_file}', [string]$PID); Start-Sleep -Seconds 60\""
            )
        }

        fn alive(&self) -> bool {
            let Ok(pid) = std::fs::read_to_string(&self.pid_file) else {
                return false;
            };
            let Ok(pid) = pid.trim().parse::<u32>() else {
                return false;
            };
            use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};

            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
                fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
            }
            const SYNCHRONIZE: u32 = 0x0010_0000;
            const WAIT_TIMEOUT: u32 = 258;
            // SAFETY: OpenProcess returns an owned handle or null.
            let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
            if handle.is_null() {
                return false;
            }
            // SAFETY: The handle is valid and stays open until the wait returns.
            let _owned = unsafe { OwnedHandle::from_raw_handle(handle) };
            unsafe { WaitForSingleObject(handle, 0) == WAIT_TIMEOUT }
        }

        fn wait_until_alive(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !self.alive() {
                assert!(
                    Instant::now() < deadline,
                    "等待孙进程启动超时（{}）",
                    self.pid_file.display()
                );
                thread::sleep(Duration::from_millis(20));
            }
        }

        fn assert_dead(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.alive() {
                assert!(
                    Instant::now() < deadline,
                    "进程树未被杀：孙进程仍存在（{}）",
                    self.pid_file.display()
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[cfg(unix)]
    struct TreeProbe {
        _dir: TempDir,
        pid_file: PathBuf,
    }

    #[cfg(unix)]
    impl TreeProbe {
        fn new(tag: &str) -> Self {
            let dir = TempDir::new(tag);
            let pid_file = dir.join("child.pid");
            Self {
                _dir: dir,
                pid_file,
            }
        }

        /// 命令树：sh（直接子进程）→ 后台 sleep 30（孙进程）；pid 落盘供探测。
        fn command(&self) -> String {
            format!("sleep 30 & echo $! > '{}'; wait", self.pid_file.display())
        }

        fn child_pid(&self) -> Option<u32> {
            std::fs::read_to_string(&self.pid_file)
                .ok()?
                .trim()
                .parse()
                .ok()
        }

        fn alive(&self) -> bool {
            let Some(pid) = self.child_pid() else {
                return false;
            };
            Command::new("kill")
                .arg("-0")
                .arg(pid.to_string())
                .status()
                .map(|status| status.success())
                .unwrap_or(false)
        }

        fn wait_until_alive(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !self.alive() {
                assert!(Instant::now() < deadline, "等待孙进程启动超时");
                thread::sleep(Duration::from_millis(20));
            }
        }

        fn assert_dead(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.alive() {
                assert!(Instant::now() < deadline, "进程树未被杀：孙进程仍存在");
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn workspace_command_cancellation_reclaims_descendants() {
        let probe = TreeProbe::new("workspace-cancel");
        let cancelled = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(15);
        thread::scope(|scope| {
            let execution = scope.spawn(|| {
                run_workspace_command(probe._dir.path(), &probe.command(), deadline, || {
                    cancelled.load(Ordering::Acquire)
                })
                .unwrap()
            });
            probe.wait_until_alive();
            cancelled.store(true, Ordering::Release);
            let result = execution.join().unwrap();
            assert!(result.cancelled);
            assert!(!result.timed_out);
            probe.assert_dead();
        });
    }

    #[test]
    fn process_tree_is_killed_on_ddl_expiry_and_drop() {
        let workers = sekai::sekai_device_list::DeviceList::new();
        for task_name in ["pc.exec", "pc.job"] {
            let (tasks, _) = agent_registries(None).unwrap();
            let factory = tasks.get(task_name).unwrap();

            // 1) DDL 到期分支：poll 返回 Failed(Timeout)，整棵进程树被杀。
            let probe = TreeProbe::new(&format!("ddl-{task_name}"));
            let mut handler = factory(probe.command().as_bytes()).unwrap();
            probe.wait_until_alive();
            let mut context = TaskContext {
                now_mono_ms: 0,
                deadline_mono_ms: 50,
                now_unix_ms: None,
                workers: &workers,
            };
            assert!(
                matches!(handler.poll(&mut context), TaskPoll::Pending { .. }),
                "{task_name} 首次 poll 应 Pending"
            );
            context.now_mono_ms = 100;
            match handler.poll(&mut context) {
                TaskPoll::Failed(error) => assert_eq!(error.code, ErrorCode::Timeout),
                other => panic!("{task_name} DDL 到期应 Failed(Timeout)：{other:?}"),
            }
            probe.assert_dead();

            // 2) Drop 兜底（运行时 DDL/取消丢弃任务）：同样不能留孤儿孙进程。
            let probe = TreeProbe::new(&format!("drop-{task_name}"));
            let handler = factory(probe.command().as_bytes()).unwrap();
            probe.wait_until_alive();
            drop(handler);
            probe.assert_dead();
        }
    }

    // ---- 子进程 stdin（P2） ----

    #[test]
    fn spawn_shell_does_not_inherit_worker_stdin() {
        // P2：子进程 stdin 必须是 null。让命令读 stdin：继承 Worker 的
        // stdin（终端/管道）会挂住；Stdio::null() 下立即 EOF。
        let command = if cfg!(windows) {
            "set /p line= & if defined line (echo got-input) else (echo eof)"
        } else {
            "if read line; then echo got-input; else echo eof; fi"
        };
        let mut child = spawn_shell(command).expect("启动命令失败");
        let mut stdout = child.child.stdout.take().expect("stdout 已 piped");
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let mut out = String::new();
            let _ = stdout.read_to_string(&mut out);
            let _ = sender.send(out);
        });
        let out = match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(out) => out,
            Err(_) => {
                kill_process_tree(&mut child);
                panic!("子进程仍在等待 stdin：继承未被切断（应为 Stdio::null）");
            }
        };
        let _ = child.child.wait();
        assert!(
            out.to_ascii_lowercase().contains("eof"),
            "子进程 stdin 应为空（NUL//dev/null）：{out:?}"
        );
    }

    #[test]
    fn pc_exec_timeout_marker_is_wellformed() {
        // 直接单测组装函数：未截断时只有超时标记行，不额外加 [[truncated]]。
        let out = assemble_bounded(
            "exit=-1\n",
            b"partial output",
            false,
            Some(10_000),
            MAX_PAYLOAD,
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with("exit=-1\npartial output\n[[timeout after 10000ms]]"),
            "{text}"
        );
        assert!(!text.contains(MARKER_TRUNCATED), "{text}");
    }

    // ---- 组装辅助 ----

    #[test]
    fn truncate_utf8_respects_char_boundary() {
        // "a你b"：a(1) + 你(3) + b(1)。
        let bytes = "a你b".as_bytes();
        let (kept, truncated) = truncate_utf8(bytes, 4);
        assert_eq!(kept, "a你".as_bytes());
        assert!(truncated);
        let (kept, truncated) = truncate_utf8(bytes, 5);
        assert_eq!(kept, bytes);
        assert!(!truncated);
    }

    #[test]
    fn assemble_bounded_is_utf8_lossy() {
        // B4.7/P7：非法字节不能原样透传给 Router（Router 侧 encoding 恒 utf8）。
        let out = assemble_bounded(
            "exit=0\n",
            &[0xFF, 0xFE, b'o', b'k'],
            false,
            None,
            MAX_PAYLOAD,
        );
        let text = String::from_utf8(out).expect("结果必须是合法 UTF-8");
        assert!(text.starts_with("exit=0\n"), "{text:?}");
        assert_eq!(text.matches('\u{FFFD}').count(), 2, "{text:?}");
        assert!(text.ends_with("ok"), "{text:?}");
    }

    #[test]
    fn assemble_bounded_fits_limit_with_multibyte_body() {
        let body: Vec<u8> = "世界".repeat(4_000).into_bytes();
        let out = assemble_bounded("exit=0\n", &body, false, None, MAX_PAYLOAD);
        assert!(out.len() <= MAX_PAYLOAD, "{}", out.len());
        // 输出仍是合法 UTF-8 且带截断标记。
        let text = String::from_utf8(out.clone()).expect("应按字符边界截断");
        assert!(text.contains(MARKER_TRUNCATED), "{text}");
        assert!(text.starts_with("exit=0\n"), "{text}");
        assert!(
            out.len() > MAX_PAYLOAD - 64,
            "应尽量用满预算：{}",
            out.len()
        );
    }

    #[test]
    fn assemble_bounded_marks_prior_truncation() {
        // body 本身已丢过字节（尾部滑窗）时必须带标记，即使没再截。
        let body = vec![b'x'; 16];
        let out = assemble_bounded("exit=0\n", &body, true, None, MAX_PAYLOAD);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(MARKER_TRUNCATED), "{text}");
        assert!(
            text.ends_with(&format!("exit=0\nxxxxxxxxxxxxxxxx\n{MARKER_TRUNCATED}")),
            "{text}"
        );
    }

    // ---- echo / sleep 回归 ----

    #[test]
    fn echo_and_sleep_tasks_advance() {
        let (tasks, _) = host_registries(ChipFamily::Esp32).unwrap();
        let workers = sekai::sekai_device_list::DeviceList::new();

        let factory = tasks.get("echo").unwrap();
        let mut handler = factory(b"payload").unwrap();
        let mut context = TaskContext {
            now_mono_ms: 0,
            deadline_mono_ms: 500,
            now_unix_ms: None,
            workers: &workers,
        };
        match handler.poll(&mut context) {
            TaskPoll::Done(result) => assert_eq!(result, b"payload"),
            other => panic!("echo 应立即完成：{other:?}"),
        }

        let factory = tasks.get("sleep").unwrap();
        let mut handler = factory(b"100").unwrap();
        let mut context = TaskContext {
            now_mono_ms: 0,
            deadline_mono_ms: 500,
            now_unix_ms: None,
            workers: &workers,
        };
        assert!(matches!(
            handler.poll(&mut context),
            TaskPoll::Pending { .. }
        ));
        context.now_mono_ms = 100;
        match handler.poll(&mut context) {
            TaskPoll::Done(result) => assert!(result.is_empty()),
            other => panic!("sleep 到期应完成：{other:?}"),
        }
    }

    #[test]
    fn host_registries_register_gpio_and_tasks() {
        let (tasks, mut tools) = host_registries(ChipFamily::Esp32).unwrap();
        assert!(tasks.contains("echo"));
        assert!(tasks.contains("sleep"));
        for name in sekai_gpio::GPIO_TOOL_NAMES {
            assert!(tools.contains(name), "缺少工具 {name}");
        }
        // virtual gpio 真实可用：配置 IO4 为输入后读到低电平。
        call_tool(&mut tools, "gpio.config", b"IO4 in").unwrap();
        let result = call_tool(&mut tools, "gpio.read", b"IO4").unwrap();
        let text = String::from_utf8(result).unwrap();
        assert!(text.contains("pin=IO4"), "{text}");
        assert!(text.contains("level=0"), "{text}");
    }

    // ---- pc.job ----

    /// 用真实时间驱动任务 poll 直到终结（或超时失败）。
    fn drive_task(handler: &mut dyn TaskHandler, deadline_ms: u64) -> TaskPoll {
        let workers = sekai::sekai_device_list::DeviceList::new();
        let started = Instant::now();
        loop {
            let now = started.elapsed().as_millis() as u64;
            let mut context = TaskContext {
                now_mono_ms: now,
                deadline_mono_ms: now + deadline_ms,
                now_unix_ms: None,
                workers: &workers,
            };
            match handler.poll(&mut context) {
                TaskPoll::Pending { .. } => thread::sleep(Duration::from_millis(10)),
                final_poll => return final_poll,
            }
        }
    }

    #[test]
    fn pc_job_short_command_completes_with_exit_zero() {
        let (tasks, _) = agent_registries(None).unwrap();
        let factory = tasks.get("pc.job").unwrap();
        let mut handler = factory(b"echo hello-job").unwrap();
        match drive_task(handler.as_mut(), 15_000) {
            TaskPoll::Done(payload) => {
                let text = String::from_utf8(payload).unwrap();
                assert!(text.starts_with("exit=0\n"), "{text}");
                assert!(text.contains("hello-job"), "{text}");
            }
            other => panic!("pc.job 应正常完成：{other:?}"),
        }
    }

    #[test]
    fn pc_job_empty_command_is_rejected() {
        let (tasks, _) = agent_registries(None).unwrap();
        let factory = tasks.get("pc.job").unwrap();
        let error = expect_factory_err(factory(b"   "));
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        assert!(error.message.contains("pc.job"), "{}", error.message);
    }

    #[test]
    fn pc_job_long_command_is_killed_at_ddl() {
        let (tasks, _) = agent_registries(None).unwrap();
        let factory = tasks.get("pc.job").unwrap();
        // 长命令：DDL 到期必须杀进程并 Failed(Timeout)。
        let command = if cfg!(windows) {
            "ping -n 30 127.0.0.1"
        } else {
            "sleep 30"
        };
        let mut handler = factory(command.as_bytes()).unwrap();
        let workers = sekai::sekai_device_list::DeviceList::new();
        // 首个 poll：未到期 → Pending。
        let mut context = TaskContext {
            now_mono_ms: 0,
            deadline_mono_ms: 50,
            now_unix_ms: None,
            workers: &workers,
        };
        assert!(matches!(
            handler.poll(&mut context),
            TaskPoll::Pending { .. }
        ));
        // DDL 已过 → 杀进程 + Failed(Timeout)。
        context.now_mono_ms = 100;
        match handler.poll(&mut context) {
            TaskPoll::Failed(error) => assert_eq!(error.code, ErrorCode::Timeout),
            other => panic!("DDL 到期应 Failed(Timeout)：{other:?}"),
        }
        drop(handler); // Drop 兜底杀进程。
    }

    #[test]
    fn pc_job_keeps_tail_of_big_output() {
        let (tasks, _) = agent_registries(None).unwrap();
        let dir = TempDir::new("jobtail");
        let file = dir.join("big.bin");
        let mut body = vec![b'a'; 6_000];
        body.extend_from_slice(b"--tail-marker--");
        std::fs::write(&file, &body).unwrap();
        let command = if cfg!(windows) {
            format!("type {}", file.to_string_lossy())
        } else {
            format!("cat {}", file.to_string_lossy())
        };
        let factory = tasks.get("pc.job").unwrap();
        let mut handler = factory(command.as_bytes()).unwrap();
        match drive_task(handler.as_mut(), 15_000) {
            TaskPoll::Done(payload) => {
                assert!(payload.len() <= MAX_PAYLOAD, "{}", payload.len());
                let text = String::from_utf8(payload).unwrap();
                assert!(text.starts_with("exit=0\n"), "{text}");
                // 尾部保留：结尾可见；头部 a 已被滑窗丢弃（6000 → ~4000）。
                assert!(text.contains("tail-marker"), "{text}");
                assert!(text.contains(MARKER_TRUNCATED), "{text}");
                assert!(
                    text.matches('a').count() < 6_000,
                    "头部应被丢弃：{}",
                    text.matches('a').count()
                );
            }
            other => panic!("pc.job 应正常完成：{other:?}"),
        }
    }

    // ---- pc.ask ----

    #[test]
    fn pc_ask_without_channel_fails_actionably() {
        let (tasks, _) = agent_registries(None).unwrap();
        let factory = tasks.get("pc.ask").unwrap();
        let error = expect_factory_err(factory(" 你好 ".as_bytes()));
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        assert!(error.message.contains("--llm"), "{}", error.message);

        let error = expect_factory_err(factory(b"   "));
        assert!(error.message.contains("为空"), "{}", error.message);
    }

    #[test]
    fn pc_ask_returns_answer_from_transport() {
        let llm: Arc<dyn PromptTransport> = Arc::new(FakeTransport {
            answer: Ok(String::from("这是回答")),
        });
        let (tasks, _) = agent_registries(Some(llm)).unwrap();
        let factory = tasks.get("pc.ask").unwrap();
        let mut handler = factory(" 问题 ".as_bytes()).unwrap();
        match drive_task(handler.as_mut(), 5_000) {
            TaskPoll::Done(payload) => assert_eq!(payload, "这是回答".as_bytes()),
            other => panic!("pc.ask 应完成：{other:?}"),
        }
    }

    #[test]
    fn pc_ask_maps_transport_errors() {
        // 非 timeout 错误 → InvalidArgument；timeout → Timeout。
        for (answer, expected_code) in [
            (
                Err(PromptError::new("unreachable", "连不上")),
                ErrorCode::InvalidArgument,
            ),
            (
                Err(PromptError::new("timeout", "上游超时")),
                ErrorCode::Timeout,
            ),
        ] {
            let llm: Arc<dyn PromptTransport> = Arc::new(FakeTransport { answer });
            let (tasks, _) = agent_registries(Some(llm)).unwrap();
            let factory = tasks.get("pc.ask").unwrap();
            let mut handler = factory("问".as_bytes()).unwrap();
            match drive_task(handler.as_mut(), 5_000) {
                TaskPoll::Failed(error) => {
                    assert_eq!(error.code, expected_code, "{}", error.message);
                    assert!(error.message.contains("pc.ask"), "{}", error.message);
                }
                other => panic!("pc.ask 应失败：{other:?}"),
            }
        }
    }

    #[test]
    fn pc_ask_answer_is_bounded() {
        let llm: Arc<dyn PromptTransport> = Arc::new(FakeTransport {
            answer: Ok("答".repeat(9_999)),
        });
        let (tasks, _) = agent_registries(Some(llm)).unwrap();
        let factory = tasks.get("pc.ask").unwrap();
        let mut handler = factory("问".as_bytes()).unwrap();
        match drive_task(handler.as_mut(), 5_000) {
            TaskPoll::Done(payload) => {
                assert!(payload.len() <= MAX_PAYLOAD, "{}", payload.len());
                let text = String::from_utf8(payload).unwrap();
                assert!(text.contains(MARKER_TRUNCATED), "{text}");
            }
            other => panic!("pc.ask 应完成：{other:?}"),
        }
    }

    // ---- pc.ask 取消（P8） ----

    /// 组装一个可取消的假通道与 pc.ask 任务，并等其工作线程真正开始阻塞。
    fn cancellable_ask_task() -> (
        Box<dyn TaskHandler>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
    ) {
        let started = Arc::new(AtomicBool::new(false));
        let cancelled_seen = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let llm: Arc<dyn PromptTransport> = Arc::new(CancellableTransport {
            started: started.clone(),
            cancelled_seen: cancelled_seen.clone(),
            finished: finished.clone(),
        });
        let (tasks, _) = agent_registries(Some(llm)).unwrap();
        let factory = tasks.get("pc.ask").unwrap();
        let handler = factory("问".as_bytes()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline, "pc.ask 工作线程未启动");
            thread::sleep(Duration::from_millis(5));
        }
        (handler, started, cancelled_seen, finished)
    }

    /// 等取消被观察到、工作线程退出（有界）。
    fn wait_thread_finished(finished: &AtomicBool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !finished.load(Ordering::Relaxed) {
            assert!(
                Instant::now() < deadline,
                "pc.ask 工作线程未退出（取消未生效）"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn pc_ask_task_ddl_expiry_cancels_worker_thread() {
        let (mut handler, _started, cancelled_seen, finished) = cancellable_ask_task();
        let workers = sekai::sekai_device_list::DeviceList::new();
        // deadline == now → is_expired()。
        let mut context = TaskContext {
            now_mono_ms: 0,
            deadline_mono_ms: 0,
            now_unix_ms: None,
            workers: &workers,
        };
        match handler.poll(&mut context) {
            TaskPoll::Failed(error) => assert_eq!(error.code, ErrorCode::Timeout),
            other => panic!("DDL 到期应 Failed(Timeout)：{other:?}"),
        }
        wait_thread_finished(&finished);
        assert!(
            cancelled_seen.load(Ordering::Relaxed),
            "工作线程未观察到取消标志（丢弃接收端不足以结束阻塞 Socket）"
        );
    }

    #[test]
    fn pc_ask_task_drop_cancels_worker_thread() {
        // 运行时因 DDL/取消直接丢弃任务（不会再 poll）：Drop 也要能唤醒线程。
        let (handler, _started, cancelled_seen, finished) = cancellable_ask_task();
        drop(handler);
        wait_thread_finished(&finished);
        assert!(
            cancelled_seen.load(Ordering::Relaxed),
            "Drop 未设置取消标志，工作线程只能等满整个 ask 预算"
        );
    }

    // ---- DSH 工具桥（dsh.call / dsh.tools） ----

    /// 假 DSH 工具桥：记录每次调用（method/tool/arguments/timeout_ms），
    /// 响应由测试闭包决定。
    #[allow(clippy::type_complexity)]
    struct FakeDshBridge {
        calls: Mutex<Vec<Json>>,
        tool_response: Box<dyn Fn(&str, &Json) -> Result<Json, PromptError> + Send + Sync>,
        list_response: Box<dyn Fn() -> Result<Json, PromptError> + Send + Sync>,
    }

    impl FakeDshBridge {
        fn new(
            tool_response: impl Fn(&str, &Json) -> Result<Json, PromptError> + Send + Sync + 'static,
            list_response: impl Fn() -> Result<Json, PromptError> + Send + Sync + 'static,
        ) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                tool_response: Box::new(tool_response),
                list_response: Box::new(list_response),
            }
        }

        fn recorded(&self) -> Vec<Json> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl DshToolTransport for FakeDshBridge {
        fn call_tool(
            &self,
            name: &str,
            arguments: &Json,
            timeout_ms: u64,
            _cancelled: &AtomicBool,
        ) -> Result<Json, PromptError> {
            self.calls.lock().unwrap().push(Json::object(vec![
                ("method", Json::from("dsh_tool")),
                ("tool", Json::from(name)),
                ("arguments", arguments.clone()),
                ("timeout_ms", Json::from(timeout_ms)),
            ]));
            (self.tool_response)(name, arguments)
        }

        fn list_tools(
            &self,
            timeout_ms: u64,
            _cancelled: &AtomicBool,
        ) -> Result<Json, PromptError> {
            self.calls.lock().unwrap().push(Json::object(vec![
                ("method", Json::from("dsh_tools")),
                ("timeout_ms", Json::from(timeout_ms)),
            ]));
            (self.list_response)()
        }
    }

    /// 可取消的假桥：模拟最长 30s 的阻塞调用，记录是否观察到取消/线程已退出。
    struct CancellableDshBridge {
        started: Arc<AtomicBool>,
        cancelled_seen: Arc<AtomicBool>,
        finished: Arc<AtomicBool>,
    }

    impl DshToolTransport for CancellableDshBridge {
        fn call_tool(
            &self,
            _name: &str,
            _arguments: &Json,
            _timeout_ms: u64,
            cancelled: &AtomicBool,
        ) -> Result<Json, PromptError> {
            self.started.store(true, Ordering::Relaxed);
            let deadline = Instant::now() + Duration::from_secs(30);
            while !cancelled.load(Ordering::Relaxed) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            let seen = cancelled.load(Ordering::Relaxed);
            self.cancelled_seen.store(seen, Ordering::Relaxed);
            self.finished.store(true, Ordering::Relaxed);
            Err(PromptError::new(
                if seen { "cancelled" } else { "timeout" },
                "测试桥",
            ))
        }

        fn list_tools(&self, timeout_ms: u64, cancelled: &AtomicBool) -> Result<Json, PromptError> {
            self.call_tool("", &Json::Null, timeout_ms, cancelled)
        }
    }

    fn dsh_host_with(bridge: Arc<dyn DshToolTransport>) -> (TaskRegistry, ToolRegistry) {
        agent_registries_for_inputs_with_dsh_tools(None, LlmMode::Off, None, &[], Some(bridge))
            .unwrap()
    }

    #[test]
    fn dsh_tools_registration_is_gated_by_transport() {
        // 旧入口 / 未注入传输：不注册 dsh.*。
        let (tasks, tools) = agent_registries(None).unwrap();
        for name in ["dsh.call", "dsh.tools"] {
            assert!(!tasks.contains(name), "默认不应注册 {name}");
            assert!(!tools.contains(name), "{name} 不应是 Tool");
        }
        let (tasks, _) = agent_registries_for_inputs(None, LlmMode::Off, None, &[]).unwrap();
        assert!(!tasks.contains("dsh.call"));
        assert!(!tasks.contains("dsh.tools"));

        // 注入传输后才注册，且必须是 Task（非阻塞帧循环）。
        let bridge: Arc<dyn DshToolTransport> =
            Arc::new(FakeDshBridge::new(|_, _| Ok(Json::Null), || Ok(Json::Null)));
        let (tasks, tools) = dsh_host_with(bridge);
        for name in ["dsh.call", "dsh.tools"] {
            assert!(tasks.contains(name), "缺少任务 {name}");
            assert!(!tools.contains(name), "{name} 不应是 Tool");
        }
    }

    #[test]
    fn pc_info_reports_dsh_tools_state() {
        let (_, mut tools) = agent_registries(None).unwrap();
        let text = String::from_utf8(call_tool(&mut tools, "pc.info", b"").unwrap()).unwrap();
        assert!(text.contains("dsh_tools=off\n"), "{text}");

        let bridge: Arc<dyn DshToolTransport> =
            Arc::new(FakeDshBridge::new(|_, _| Ok(Json::Null), || Ok(Json::Null)));
        let (_, mut tools) = dsh_host_with(bridge);
        let text = String::from_utf8(call_tool(&mut tools, "pc.info", b"").unwrap()).unwrap();
        assert!(text.contains("dsh_tools=on\n"), "{text}");
    }

    #[test]
    fn dsh_call_returns_text_and_records_arguments() {
        let bridge = Arc::new(FakeDshBridge::new(
            |name, arguments| {
                Ok(Json::object(vec![
                    ("is_error", Json::Bool(false)),
                    ("value", Json::Null),
                    (
                        "text",
                        Json::from(format!(
                            "tool:{name}:{}",
                            arguments.get("path").and_then(Json::as_str).unwrap_or("")
                        )),
                    ),
                    ("truncated", Json::Bool(false)),
                ]))
            },
            || Ok(Json::object(vec![("tools", Json::Array(Vec::new()))])),
        ));
        let bridge_trait: Arc<dyn DshToolTransport> = bridge.clone();
        let (tasks, _) = dsh_host_with(bridge_trait);
        let factory = tasks.get("dsh.call").unwrap();
        let mut handler = factory(br#"{"tool":"read","arguments":{"path":"a.txt"}}"#).unwrap();
        match drive_task(handler.as_mut(), 5_000) {
            TaskPoll::Done(payload) => assert_eq!(payload, b"tool:read:a.txt"),
            other => panic!("dsh.call 应完成：{other:?}"),
        }
        let calls = bridge.recorded();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(
            calls[0].get("method").and_then(Json::as_str),
            Some("dsh_tool")
        );
        assert_eq!(calls[0].get("tool").and_then(Json::as_str), Some("read"));
        assert_eq!(
            calls[0]
                .get_path(&["arguments", "path"])
                .and_then(Json::as_str),
            Some("a.txt")
        );
        // 缺省 timeout：环境变量未显式设置时取默认 300000，且始终在钳制区间。
        let timeout = calls[0].get("timeout_ms").and_then(Json::as_u64).unwrap();
        assert!((1_000..=600_000).contains(&timeout), "{timeout}");
        // arguments 缺省为 {}。
        assert!(calls[0].get("arguments").is_some());
    }

    #[test]
    fn dsh_call_timeout_is_clamped_and_args_are_validated() {
        let bridge = Arc::new(FakeDshBridge::new(
            |_, _| Ok(Json::object(vec![("text", Json::from("ok"))])),
            || Ok(Json::Null),
        ));
        let bridge_trait: Arc<dyn DshToolTransport> = bridge.clone();
        let (tasks, _) = dsh_host_with(bridge_trait);
        let factory = tasks.get("dsh.call").unwrap();

        for (raw, expected) in [
            (br#"{"tool":"read","timeout_ms":1}"#.as_slice(), 1_000u64),
            (
                br#"{"tool":"read","timeout_ms":9999999}"#.as_slice(),
                600_000u64,
            ),
            (br#"{"tool":"read"}"#.as_slice(), 0u64),
        ] {
            let mut handler = factory(raw).unwrap();
            match drive_task(handler.as_mut(), 5_000) {
                TaskPoll::Done(_) => {}
                other => panic!("dsh.call 应完成：{other:?}"),
            }
            let calls = bridge.recorded();
            let recorded = calls
                .last()
                .unwrap()
                .get("timeout_ms")
                .and_then(Json::as_u64)
                .unwrap();
            if expected == 0 {
                assert!((1_000..=600_000).contains(&recorded), "{recorded}");
            } else {
                assert_eq!(recorded, expected);
            }
        }

        // 非法参数在工厂阶段即拒绝（InvalidArgument）。
        for bad in [
            b"".as_slice(),
            b"  ".as_slice(),
            b"not-json".as_slice(),
            br#"[]"#.as_slice(),
            br#"{}"#.as_slice(),
            br#"{"tool":"   "}"#.as_slice(),
            br#"{"tool":"read","timeout_ms":"soon"}"#.as_slice(),
        ] {
            let error = expect_factory_err(factory(bad));
            assert_eq!(error.code, ErrorCode::InvalidArgument, "{bad:?}: {error}");
            assert!(error.message.contains("dsh.call"), "{}", error.message);
        }
    }

    #[test]
    fn dsh_call_tool_self_error_is_internal() {
        let bridge: Arc<dyn DshToolTransport> = Arc::new(FakeDshBridge::new(
            |_, _| {
                Ok(Json::object(vec![
                    ("is_error", Json::Bool(true)),
                    (
                        "error",
                        Json::object(vec![
                            ("name", Json::from("read")),
                            ("code", Json::from("EACCES")),
                        ]),
                    ),
                    ("text", Json::from("工具内部失败")),
                ]))
            },
            || Ok(Json::Null),
        ));
        let (tasks, _) = dsh_host_with(bridge);
        let factory = tasks.get("dsh.call").unwrap();
        let mut handler = factory(br#"{"tool":"read"}"#).unwrap();
        match drive_task(handler.as_mut(), 5_000) {
            TaskPoll::Failed(error) => {
                assert_eq!(error.code, ErrorCode::Internal);
                assert!(error.message.contains("工具内部失败"), "{}", error.message);
            }
            other => panic!("工具自身失败应 Failed(Internal)：{other:?}"),
        }
    }

    #[test]
    fn dsh_call_maps_bridge_error_codes() {
        for (code, expected) in [
            ("timeout", ErrorCode::Timeout),
            ("cancelled", ErrorCode::Timeout),
            ("invalid_arguments", ErrorCode::InvalidArgument),
            ("disabled", ErrorCode::Unsupported),
            ("no_agent", ErrorCode::Unsupported),
            ("unavailable", ErrorCode::Unsupported),
            ("policy_denied", ErrorCode::Internal),
            ("unknown_tool", ErrorCode::Internal),
            ("bridge_error", ErrorCode::Internal),
        ] {
            let bridge: Arc<dyn DshToolTransport> = Arc::new(FakeDshBridge::new(
                move |_, _| Err(PromptError::new(code, "桥层失败")),
                || Ok(Json::Null),
            ));
            let (tasks, _) = dsh_host_with(bridge);
            let factory = tasks.get("dsh.call").unwrap();
            let mut handler = factory(br#"{"tool":"read"}"#).unwrap();
            match drive_task(handler.as_mut(), 5_000) {
                TaskPoll::Failed(error) => {
                    assert_eq!(error.code, expected, "{code}: {}", error.message);
                    assert!(error.message.contains("桥层失败"), "{}", error.message);
                }
                other => panic!("{code} 应 Failed：{other:?}"),
            }
        }
    }

    #[test]
    fn dsh_call_output_is_bounded_and_marks_truncation() {
        // 超长 text：按字符边界截断到 MAX_PAYLOAD 并追加 [[truncated]]。
        let bridge: Arc<dyn DshToolTransport> = Arc::new(FakeDshBridge::new(
            |_, _| {
                Ok(Json::object(vec![
                    ("text", Json::from("答".repeat(9_999))),
                    ("truncated", Json::Bool(false)),
                ]))
            },
            || Ok(Json::Null),
        ));
        let (tasks, _) = dsh_host_with(bridge);
        let factory = tasks.get("dsh.call").unwrap();
        let mut handler = factory(br#"{"tool":"read"}"#).unwrap();
        match drive_task(handler.as_mut(), 5_000) {
            TaskPoll::Done(payload) => {
                assert!(payload.len() <= MAX_PAYLOAD, "{}", payload.len());
                let text = String::from_utf8(payload).expect("结果必须是合法 UTF-8");
                assert!(text.ends_with(MARKER_TRUNCATED), "{text}");
            }
            other => panic!("dsh.call 应完成：{other:?}"),
        }

        // 对端标了 truncated=true（短文本）：也要补 [[truncated]] 标记。
        let bridge: Arc<dyn DshToolTransport> = Arc::new(FakeDshBridge::new(
            |_, _| {
                Ok(Json::object(vec![
                    ("text", Json::from("短")),
                    ("truncated", Json::Bool(true)),
                ]))
            },
            || Ok(Json::Null),
        ));
        let (tasks, _) = dsh_host_with(bridge);
        let factory = tasks.get("dsh.call").unwrap();
        let mut handler = factory(br#"{"tool":"read"}"#).unwrap();
        match drive_task(handler.as_mut(), 5_000) {
            TaskPoll::Done(payload) => {
                let text = String::from_utf8(payload).unwrap();
                assert!(text.contains("短"), "{text}");
                assert!(text.ends_with(MARKER_TRUNCATED), "{text}");
            }
            other => panic!("dsh.call 应完成：{other:?}"),
        }
    }

    #[test]
    fn dsh_tools_formats_listing_with_first_line_and_200_chars() {
        let long = format!("首行{}", "x".repeat(300));
        let bridge: Arc<dyn DshToolTransport> = Arc::new(FakeDshBridge::new(
            |_, _| Ok(Json::Null),
            move || {
                Ok(Json::object(vec![
                    (
                        "tools",
                        Json::Array(vec![
                            Json::object(vec![
                                ("name", Json::from("read")),
                                ("description", Json::from("读文件\n第二行")),
                            ]),
                            Json::object(vec![
                                ("name", Json::from("glob")),
                                ("description", Json::from(long.clone())),
                            ]),
                            Json::from("grep"),
                        ]),
                    ),
                    ("count", Json::num(3)),
                ]))
            },
        ));
        let (tasks, _) = dsh_host_with(bridge);
        let factory = tasks.get("dsh.tools").unwrap();
        let mut handler = factory(b"").unwrap();
        match drive_task(handler.as_mut(), 5_000) {
            TaskPoll::Done(payload) => {
                let text = String::from_utf8(payload).expect("清单必须是 UTF-8");
                let lines: Vec<&str> = text.lines().collect();
                assert_eq!(lines[0], "read — 读文件", "{text}");
                assert_eq!(lines[2], "grep", "{text}");
                assert!(!text.contains("第二行"), "描述应只取首行：{text}");
                let description = lines[1]
                    .strip_prefix("glob — ")
                    .expect("第二行应是 glob 描述");
                assert_eq!(description.chars().count(), 200, "{description}");
            }
            other => panic!("dsh.tools 应完成：{other:?}"),
        }
    }

    #[test]
    fn dsh_tools_listing_is_bounded_and_errors_map() {
        let bridge: Arc<dyn DshToolTransport> = Arc::new(FakeDshBridge::new(
            |_, _| Ok(Json::Null),
            || {
                let items: Vec<Json> = (0..200)
                    .map(|index| {
                        Json::object(vec![
                            ("name", Json::from(format!("tool-{index}"))),
                            ("description", Json::from("描述".repeat(80))),
                        ])
                    })
                    .collect();
                Ok(Json::object(vec![("tools", Json::Array(items))]))
            },
        ));
        let (tasks, _) = dsh_host_with(bridge);
        let factory = tasks.get("dsh.tools").unwrap();
        let mut handler = factory(b"").unwrap();
        match drive_task(handler.as_mut(), 5_000) {
            TaskPoll::Done(payload) => {
                assert!(payload.len() <= MAX_PAYLOAD, "{}", payload.len());
                let text = String::from_utf8(payload).expect("清单必须是 UTF-8");
                assert!(text.ends_with(MARKER_TRUNCATED), "{text}");
            }
            other => panic!("dsh.tools 应完成：{other:?}"),
        }

        // 桥层错误同样按错误码映射（这里 disabled → Unsupported）。
        let bridge: Arc<dyn DshToolTransport> = Arc::new(FakeDshBridge::new(
            |_, _| Ok(Json::Null),
            || Err(PromptError::new("disabled", "dshTools 未启用")),
        ));
        let (tasks, _) = dsh_host_with(bridge);
        let factory = tasks.get("dsh.tools").unwrap();
        let mut handler = factory(b"").unwrap();
        match drive_task(handler.as_mut(), 5_000) {
            TaskPoll::Failed(error) => {
                assert_eq!(error.code, ErrorCode::Unsupported);
                assert!(
                    error.message.contains("dshTools 未启用"),
                    "{}",
                    error.message
                );
            }
            other => panic!("dsh.tools 应失败：{other:?}"),
        }
    }

    /// 组装可取消的 dsh.call 任务，并等其工作线程真正开始阻塞。
    fn cancellable_dsh_call_task() -> (Box<dyn TaskHandler>, Arc<AtomicBool>, Arc<AtomicBool>) {
        let started = Arc::new(AtomicBool::new(false));
        let cancelled_seen = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let bridge: Arc<dyn DshToolTransport> = Arc::new(CancellableDshBridge {
            started: started.clone(),
            cancelled_seen: cancelled_seen.clone(),
            finished: finished.clone(),
        });
        let (tasks, _) = dsh_host_with(bridge);
        let factory = tasks.get("dsh.call").unwrap();
        let handler = factory(br#"{"tool":"slow"}"#).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !started.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline, "dsh.call 工作线程未启动");
            thread::sleep(Duration::from_millis(5));
        }
        (handler, cancelled_seen, finished)
    }

    #[test]
    fn dsh_call_task_ddl_expiry_cancels_worker_thread() {
        let (mut handler, cancelled_seen, finished) = cancellable_dsh_call_task();
        let workers = sekai::sekai_device_list::DeviceList::new();
        let mut context = TaskContext {
            now_mono_ms: 0,
            deadline_mono_ms: 0,
            now_unix_ms: None,
            workers: &workers,
        };
        match handler.poll(&mut context) {
            TaskPoll::Failed(error) => assert_eq!(error.code, ErrorCode::Timeout),
            other => panic!("DDL 到期应 Failed(Timeout)：{other:?}"),
        }
        wait_thread_finished(&finished);
        assert!(
            cancelled_seen.load(Ordering::Relaxed),
            "工作线程未观察到取消标志（丢弃接收端不足以结束阻塞 JSONL 等待）"
        );
    }

    #[test]
    fn dsh_call_task_drop_cancels_worker_thread() {
        let (handler, cancelled_seen, finished) = cancellable_dsh_call_task();
        drop(handler);
        wait_thread_finished(&finished);
        assert!(
            cancelled_seen.load(Ordering::Relaxed),
            "Drop 未设置取消标志，工作线程只能等满整个工具预算"
        );
    }
}
