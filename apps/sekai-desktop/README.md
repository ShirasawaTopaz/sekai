# Sekai Windows x64 开发预览

开发机使用 Windows x64、Node.js 22.13 或更高版本、npm、Rust MSVC 工具链和 Visual Studio C++ Build Tools。在 `apps/sekai-desktop` 执行以下命令。

```powershell
npm ci
npm start
npm test
npm run package
```

`npm start` 通过 Forge 启动桌面应用并构建 Rust Agent 和 Worker。打包结果在 `out/sekai-desktop-win32-x64/`。复制整个目录后打开 `Sekai.exe` 即可运行，目录中包含 Electron、两个 Rust 可执行文件和 `resources/README.md`。若受限构建目录的 ACL 阻止 AppContainer 读取，请把完整预览复制到当前用户拥有的目录，并仅对该预览目录授予 AppContainer 读取及执行权限。

主窗口关闭后可从托盘恢复，托盘「退出」会结束应用与受管宿主。`Ctrl+Alt+Space` 唤起快捷窗口。将 `SEKAI_DESKTOP_QUICK_KEY` 设为 `OFF`、`SPACE` 或一个 ASCII 字母或数字即可改变行为。快捷键不可用时，托盘仍提供「快捷输入」。

## 数据迁移

1. 在 Edge 工作台打开「导出桌面数据」，保存 JSON。
2. 退出旧工作台和它的 Agent。新宿主直接使用旧数据目录中的 SQLite、插件与 Worker 设置。默认目录是 `%LOCALAPPDATA%\Sekai`。通过 `SEKAI_AGENT_DATA_DIR` 或 `Sekai.exe --data-dir PATH` 可指定目录。
3. 在 Electron 工作台选择「导入桌面数据」。已经存在的草稿、同名模板和同一设备的别名优先。前端数据默认保存在 `%APPDATA%\Sekai Desktop`。

## 插件示例

在工作区的「插件」面板选择「紧凑工作区」即可试用内置 Cordis 布局。同一个面板可以安装示例第三方页面，第三方入口出现在工作区工具栏。其 `window.sekaiPlugin` 提供 `context()` 和 `invokePanelAction(panelId, index)`。页面资源及入口与可执行文件一起安装。

在仓库根目录执行以下命令准备示例。

```powershell
cargo build --locked --manifest-path examples/sekai-plugin/Cargo.toml --target-dir target/sekai-plugin-example
$fixture = Join-Path $PWD 'target\desktop-example-fixture'
New-Item -ItemType Directory -Force $fixture | Out-Null
Copy-Item examples/sekai-plugin/desktop-ui.example.json $fixture
Copy-Item examples/sekai-plugin/desktop-ui $fixture -Recurse -Force
Copy-Item target/sekai-plugin-example/debug/sekai-plugin-example.exe $fixture
node apps/sekai-desktop/scripts/smoke.cjs target/desktop-example-fixture/desktop-ui.example.json
```

安装示例时选择上述目录中的 `desktop-ui.example.json`，授予 Manifest 请求的权限。将既有示例 Manifest 中的入口更新为 Windows 文件名即可继续使用旧式 Panel。

## 性能复测

在 Windows 11 x64、16 GB、SSD 上使用同一份 Release 包及已安装的 Edge。保持两轮测试的电源和显示设置一致。运行以下命令，脚本会建独立数据目录，载入 500 个会话、1,000 条运行和一份 20,000 行 Diff，并把数据写入 `target/sekai-desktop-benchmark.json`。

```powershell
node apps/sekai-desktop/scripts/benchmark.cjs target/desktop-example-fixture/desktop-ui.example.json
```

脚本记录每个前端 20 次进程冷启动、60 秒进程树 CPU 和私有工作集、Diff 滚动 P95，以及 Electron 连续开关第三方视图 50 次后的变化。可通过 `SEKAI_SMOKE_EXE` 指定预览副本，或通过 `SEKAI_BENCH_EDGE` 指定 Edge 路径。脚本对快捷窗口的调用会在当前桌面抢占焦点。

在交互式 Windows 桌面设置 `SEKAI_BENCH_NATIVE_HOTKEY=1` 会通过系统注册的快捷键测量焦点延迟。设置 `SEKAI_BENCH_QUICK_ONLY=1` 可单独测量这个指标。

可另外在系统显示设置的 100%、150%、200% 缩放下复核工作区、审批和插件视图边缘。启用中文输入法后，从快捷键打开窗口，检查组合输入、候选确认、任务提交和跳转运行。占用配置的快捷键后重启 Sekai，检查托盘入口。

### 2026-11-27 Release 复测

Windows 11 x64 build 26300，系统可用内存 15.82 GiB，16 个逻辑处理器。使用 Electron 44.11.6 和本机安装的 Edge。

| 指标 | Electron | Edge |
|---|---:|---:|
| 冷启动到输入可用 P95 | 424.38 ms | 943.17 ms |
| Diff 滚动帧间隔 P95 | 7.20 ms | 7.10 ms |
| 60 秒空闲 CPU / 私有工作集 | 0.07% / 97.60 MiB | 0.42% / 221.68 MiB |
| 暖机系统热键到输入焦点 P95 | 12 ms | — |
| 插件开关 50 次，空闲 30 秒 | 0 个视图，−16.37 MiB | — |

复测使用 SQLite 固定数据。采集滚动、空闲和后续指标时，两端各连接一个本机测试 Worker。系统热键计时使用 Windows 键盘事件触发，覆盖预热后的 30 次唤起。Diff 计时取连续渲染帧间隔。打包冒烟测试通过 Chromium 强制缩放覆盖 100%、150%、200%，并验证了中文组合输入和确认。真实 Windows 输入法的候选窗、系统 DPI 设置的显示效果和快捷键冲突下的托盘点击仍待实机复核。

