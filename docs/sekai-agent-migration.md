# Sekai PC Agent 安装与迁移

解压对应平台的 Sekai 发布包，将 `sekai-agent` 和 `sekai-worker` 放在同一个目录。运行 `sekai-agent console`，打开终端打印的链接。Console 和工作区会话由 Rust 宿主提供，运行依赖平台系统库。终端中的只读入口是 `sekai-agent run --workspace PATH "查找项目测试入口"`。

默认模型读取 `DEEPSEEK_API_KEY` 或 `API_KEY`。Console 也可从会话的模型下拉列表选择已启用的第三方模型。工作模式会逐次显示补丁或命令以供批准。设备页可以启动本机 Worker 并派发、取消任务。

## 桌面工作台

Windows 可运行 `sekai-agent desktop`，由 Windows 上的 Edge 应用窗口显示工作台。宿主运行期间，按 `Ctrl+Alt+Space` 唤出快捷窗口。可在启动前将 `SEKAI_DESKTOP_QUICK_KEY` 设为一个 ASCII 字母、数字、`SPACE` 或 `OFF`。快捷键占用时，仍可通过工作台的「快捷窗口」按钮切换。macOS 和 Linux 的桌面命令在系统默认浏览器中打开工作台。

桌面模式使用本机回环端口 4174，草稿和模板保存在该浏览器站点的数据中。桌面窗口关闭后，宿主继续运行，快捷键可以再次打开窗口。退出宿主可在启动终端按 Ctrl+C。首次使用可从「模型设置」提供当前进程使用的密钥，或从模型下拉列表选择已启用的插件模型。

工作区会话的运行记录包含审批、文件差异、命令退出码和输出。设备查询可从快捷窗口选择多台已连接设备。支持磁盘查询的 Worker 会返回工作目录所在磁盘的可用字节。

接入另一台电脑时，可在桌面宿主设置 `SEKAI_AGENT_WORKER_LISTEN=127.0.0.1:7421` 后启动 Sekai。若桌面电脑已有可登录的 SSH 服务，在另一台电脑运行以下命令，把两端的回环端口连接起来。

```text
ssh -N -L 127.0.0.1:7421:127.0.0.1:7421 USER@DESKTOP
```

在 Sekai 的设备页打开「接入设备」，将命令复制到另一台电脑执行。重新连接时沿用同一个设备 ID。设备上线后，可先查询系统信息核对目标。

设备任务在派发前记录请求 ID。宿主重启时把没有终态的设备任务标为「终态未知」。客户端重试同一请求 ID 时读回已保存的任务及其状态。

## 导入 DSH Worker 配置

关闭 Console 后运行以下命令。`PROFILE` 接受包含 `sekai-worker` 的旧 Cordis YAML 补丁或该 Worker 的 YAML 配置对象。

```text
sekai-agent import-dsh PROFILE --state-file STATE --data-dir DATA
sekai-agent console --data-dir DATA
```

导入读取 `routerAddr`、`workerId`、`enabled` 和 `autoConnect`。可选的 `STATE` 通常是 DSH 数据目录下的 `sekai/worker-state.json`。其中对应 Worker 最后连接成功的地址优先。省略 `--data-dir` 时，宿主使用平台应用数据目录或 `SEKAI_AGENT_DATA_DIR`。每个数据目录可成功导入一次。

已启用且开启自动连接的导入 Worker 会在 Console 启动时连接旧 Router。设备页也可以手动发起或停止连接。该 Worker 的设备任务由它连接的 Router 处理。原生 Console 管理自己网关上的设备任务。已导入的连接以 Worker 的 `--llm off` 启动，当前主机的 `pc.ask --llm router` 路径由原生 Console 启动的本机 Worker 提供。密钥、自定义可执行文件路径和 DSH 工具授权留在旧配置中。

## DSH 桥迁移清单

| 现有调用点 | 原生路径 |
| --- | --- |
| Worker 在 `--dsh-tools` 下向 V1 Router 通告 `dsh.tools` 和 `dsh.call` | 原生桌面会话直接使用 Router 工具目录和已安装的插件注册 |
| Router 模型提示根据 Worker 通告介绍两个 Task，并通过常规 Worker Task 调用 | 工作区内的模型直接看到可调用的工具及参数 Schema |
| DSH Worker 插件处理 `dsh_tools` 并列出经 allow/deny 过滤的 DSH 工具 | `read`、`glob`、`grep` 随宿主注册，插件能力在 Console 中查看 |
| DSH Worker 插件处理 `dsh_tool` 和 `dsh_cancel`，代理桥接会话的工具调用 | 默认 DSH 工具 `read`、`glob`、`grep` 由桌面会话执行，变更和测试通过 `apply_patch`、`run_command` 执行，其他工具可由受信插件提供 |
| DSH `sekai_worker_task` 与 Router `--serve` 的通用 Task 派发可显式调用这两个名字 | Console 设备页派发原生设备任务。仍通过远程 V1 Worker 使用 `dsh.*` 的调用方继续使用兼容入口，直到迁成工作区会话或原生插件 |
| 用户或外部调用通过 DSH 桥白名单启用的自定义工具 | 逐个安装对应 SDK 插件并验证调用结果，然后移除旧白名单条目 |

Windows 和 Linux 发布包附带旧 Router、Worker 和 STM32 bridge。过渡发行周期另提供 `dsh-compat` 归档，也可以沿用现有 DSH 安装。回退时先退出原生 Console，从旧 DSH profile 启动已安装的插件和旧入口。需要重装时，将同版本二进制包解压后，用 `node scripts/install-dsh-plugin.mjs --bin-dir BIN --profile PROFILE` 安装兼容包。原生会话和插件保存在 Sekai 的数据目录。关闭清单中剩余的 `dsh.*` 调用并完成回退演练后再退役兼容包。
