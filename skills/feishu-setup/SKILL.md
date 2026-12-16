---
name: feishu-setup
description: 在用户想把飞书（Feishu/Lark）接入 sekai-router 作为对话入口时使用——从零引导完成飞书企业自建应用创建、机器人能力、长连接事件订阅、权限申请、allowlist 配置，直到 sekai-router --feishu 收发验证通过（可选配置 SEKAI_IMAGE_* 启用绘图，SEKAI_FEISHU_IMAGE_INPUT=on 启用用户图片读取）。涉及 SEKAI_FEISHU_* / SEKAI_IMAGE_* 环境变量、--feishu 启动、飞书建连排障时加载。
---

# Sekai × 飞书建连引导

带你（agent）把用户的飞书接到 `sekai-router --feishu`。**权威参考是
[docs/sekai-feishu.md](../../docs/sekai-feishu.md)**（下称「设计文档」）：
协议常量、错误分类、配置表一律引用它，**不要复制数值到对话里再转述**；
本 skill 只定义引导流程与检查点。

执行原则：

- **逐步推进，检查点不过不进**：每步末尾有「检查点」，向用户确认或亲自验证
  通过后才进入下一步；失败则按「排障表」处理后重试本步。
- **凭据卫生**：App Secret、API key 绝不让用户粘贴到对话里；让用户自己
  在终端设置环境变量，你只校验「已设置且非空」（如
  `[ -n "$SEKAI_FEISHU_APP_SECRET" ]`），不回显值。
- 用户界面为飞书开放平台控制台（浏览器，用户操作）；本机操作（构建、
  启动、看日志）由你执行或给出可直接复制的命令。
- 用户全程在自己设备上操作，你不得代替用户在飞书控制台点击。

## 第 0 步：前置检查

1. Router 二进制支持该形态：`sekai-router --help`（按用户实际 PATH 或
   `target/release/sekai-router`）中**存在 `--feishu`**。
   - 不存在 → 该二进制版本**过旧**：飞书入口自 0.2.0 之后实现（见
     [CHANGELOG](../../CHANGELOG.md) 的 Unreleased 段）。让用户升级到包含
     `--feishu` 的版本（仓库内构建：`cargo build --release`），**不要**按
     设计文档手工实现该特性。
   - 存在但启动即报错 → 转「排障表」。
2. `DEEPSEEK_API_KEY` 已设置（飞书回路会真正调 LLM）。
3. 出站可直连 443（`https://open.feishu.cn`；Lark 用户为
   `https://open.larksuite.com`）。注意：V1 不支持经 HTTP 代理的 WebSocket。
4. 询问用户目标域名（国内飞书 / 海外 Lark）与使用场景（单聊 / 群聊 @ 机器人），
  后续步骤据此裁剪。

**检查点 0**：`--feishu` 在 help 中、API key 已设、443 可达。

## 第 1 步：创建飞书企业自建应用

引导用户在[飞书开放平台开发者后台](https://open.feishu.cn/app)（Lark：
<https://open.larksuite.com/app>）：

1. 「创建企业自建应用」，取名（如 `sekai-router`）。
2. 进入「凭证与基础信息」，让用户**自己**把 App ID / App Secret 设为环境
   变量（给出可复制的模板，值留空让用户填）：

   ```bash
   export SEKAI_FEISHU_APP_ID="cli_..."      # Windows PowerShell: $env:SEKAI_FEISHU_APP_ID="cli_..."
   export SEKAI_FEISHU_APP_SECRET="..."      # 同上
   ```

**检查点 1**：App ID 以 `cli_` 开头且已设入环境；Secret 已设且非空（不回显）。

## 第 2 步：机器人能力 + 长连接事件订阅 + 权限

引导用户在应用内（菜单名以控制台实际为准，锚点见设计文档 §9）：

1. 「添加应用能力」→ **机器人**。
2. 「事件与回调」→ 订阅方式选 **使用长连接接收事件**（不要填回调 URL）。
3. 添加事件：**`im.message.receive_v1`**（接收消息）。
4. 「权限管理」开通（按第 0 步场景裁剪）：
   - 单聊接收：`im:message.p2p_msg:readonly`；
   - 群聊接收：`im:message.group_at_msg:readonly`（或合并的 `im:message`）；
   - 发送：`im:message:send_as_bot`；
   - 上传图片（可选，仅在启用绘图时需要）：`im:resource`；
   - 读取用户图片/引用回复图片（可选，仅在启用 `SEKAI_FEISHU_IMAGE_INPUT=on`
     时需要）：`im:resource`（读取消息资源）与读取消息内容权限（如
     `im:message:readonly`，用于读取引用父消息）；准确 scope 以控制台与设计文档 §9 为准。
5. 让用户逐项回报勾选结果，你对照核对 scope 名。

**检查点 2**：机器人能力已添加；订阅方式为长连接；事件列表含
`im.message.receive_v1`；权限页含上述 scope。

## 第 3 步：发布应用

1. 「版本管理与发布」→ 创建版本 → 申请发布。
2. 视企业设置可能需管理员审核——提示用户找管理员放行；未发布的应用
   **不会投递事件**。

**检查点 3**：应用版本状态为「已发布 / 生效中」。

## 第 4 步：启动 Router，取 open_id / chat_id

此步**故意允许 allowlist 为空**（设计文档 §6.1：空 allowlist 拒绝所有消息
但不退出，正是为了走这一步）。

1. 你启动（临时前台任务或后台进程）：

   ```bash
   sekai-router --feishu --link tcp
   ```

   等待 stderr 出现 `飞书长连接已建立`（失败 → 排障表）。
2. 让用户**在飞书里给机器人发一条消息**（单聊直接发；群聊先拉机器人入群
   再 @ 它）。allowlist 为空，机器人会回「未授权」——这是预期行为。
3. 从 stderr 审计行抄录：`chat=<chat_id>` 与 `sender=<open_id>`
   （`ou_` 开头是用户，`oc_` 开头是会话）。
4. 停掉该进程。

**检查点 4**：拿到用户的 `open_id`（及群聊场景的 `chat_id`），进程已停。

## 第 5 步：配置 allowlist 并正式启动

1. 让用户设置（或写入其常用 profile/启动脚本）：

   ```bash
   export SEKAI_FEISHU_ALLOW_USERS="ou_..."          # 单聊：用户 open_id
   export SEKAI_FEISHU_ALLOW_CHATS="oc_..."          # 群聊：群 chat_id（可不要）
   ```

   - 只用单聊 → 仅设 `ALLOW_USERS`；群聊授权 → 设 `ALLOW_CHATS`（整群放行，
     群内仍只有 @ 机器人的消息会触发，见设计文档 §5.1）。
   - **不得使用 `*`**（启动会直接失败）。
2. 重新启动 `sekai-router --feishu`，确认无「allowlist 为空」警告。

**检查点 5**：allowlist 已设且不含 `*`；启动横幅显示 `allow_users/allow_chats`
数量 ≥1。

可选：启用绘图（不需要可跳过）。按设计文档 §8 让用户自行设置
`SEKAI_IMAGE_BASE_URL`、`SEKAI_IMAGE_API_KEY`、`SEKAI_IMAGE_MODEL`（可选
`SEKAI_IMAGE_SIZE`，形如 `1024x1024`）；API key 不得粘贴到对话里，只校验非空。
三项必须同时设置，只设一部分 Router 启动会报配置错误（退出码 2）。启用后应用需
额外开通 `im:resource` 上传图片权限（第 2 步第 4 项）。

可选：读取用户发来的图片（不需要可跳过）。按设计文档 §4.6 让用户自行设置
`SEKAI_FEISHU_IMAGE_INPUT=on`（默认 `off`），并要求主 LLM 支持 OpenAI 兼容
多模态 `image_url`（视觉模型）；同时按第 2 步第 4 项开通读取消息资源与读取消息
内容权限（`im:resource`、`im:message:readonly` 等，以控制台为准）。支持图片
消息、富文本图文与引用回复图片；单条最多 4 张、单张 ≤10 MiB、合计 ≤16 MiB，
仅内存处理不落盘。

## 第 6 步：端到端验证

让用户在飞书依次发送，你盯 stderr 审计行核对 outcome：

1. `/status` → 机器人回链路/Worker/运行状态一行。
2. 一条自然语言目标（如 `列一下当前目录有哪些文件`）→ 先收
   「已收到，正在处理…」（若 `SEKAI_FEISHU_ACK=on`，默认开），再收答案
   reply；审计行 `outcome=ok`。
3. （可选）长任务运行中发 `/cancel` → 回「已请求取消」。
4. （可选，已配置 `SEKAI_IMAGE_*` 时）发送「画一只橘猫」→ 先收到图片消息，再
   收到文本回复；审计行 `images_sent=1 images_failed=0`。
5. （可选，已开启 `SEKAI_FEISHU_IMAGE_INPUT=on` 时）发送一张图片并问「这张图
   里有什么」→ 机器人按图片内容回答；或引用一条图片消息回复「这是什么」→
   也能读取引用图片；审计行 `outcome=ok`。未开启时发图片应收到「当前未启用
   图片读取功能」。

**检查点 6**：上述检查通过；审计行无 `denied`/`error:`/`busy`（启用绘图时
`images_failed=0`）。

全部通过 → 建连完成。向用户交代：进程常驻（Ctrl-C 退出）；环境变量建议
固化到启动脚本；安全提醒（allowlist 保持最小、Secret 不入库不进聊天记录、
默认只读策略如何按需解锁——见设计文档 §6）。

## 排障表

症状 → 定位（细节一律查设计文档对应节）：

| 症状 | 定位 | 参考 |
| --- | --- | --- |
| 启动即退，退出码 3，stderr 提到 403 / 514 / `1000040350` | 凭据错 / 连接数超限（永久拒绝） | §3.6 |
| endpoint 报 `code=1`/`1000040343` 后重试不停 | 开放平台暂不可用，等或查公告 | §3.1 |
| 退出码 2 | 配置错：缺 APP_ID/SECRET、旗标冲突、allowlist 含 `*`、`SEKAI_IMAGE_*` 部分配置或非法 | §8 |
| 画图返回失败或 `image_api_error` | 图像服务不可达/超时/鉴权失败，或参数非法；核对 `SEKAI_IMAGE_BASE_URL/API_KEY/MODEL` 与审计 outcome | §4.5、§8 |
| 画图后文本回复了但收不到图片 / `images_failed>0` | 缺 `im:resource` 上传权限，或图片超出飞书大小/格式限制；看审计计数 | §4.5、§9 |
| 发图片回复「当前未启用图片读取功能」 | `SEKAI_FEISHU_IMAGE_INPUT` 未设为 `on` | §4.6、§8 |
| 读图失败 / 审计 `image_error:image_api_denied` | 缺 `im:resource` 资源读取或引用消息读取权限（如 `im:message:readonly`）；按错误里的 code 对照飞书权限页 | §4.6、§9 |
| 读图失败 / 审计 `image_error:image_too_large` 或 `image_unsupported` | 单张 >10 MiB、合计 >16 MiB 或非 PNG/JPEG/WEBP/GIF/BMP；压缩/转换后重发 | §4.6 |
| 图片已附但模型说看不到 / 返回 `agent_error` | 主模型不支持 `image_url` 多模态输入，换用视觉模型 | §4.6 |
| `飞书长连接已建立` 但发消息无任何反应 | 应用未发布（第 3 步）/ 事件未订阅 / 没选长连接 / 权限缺失 | §9、§3.5 |
| 收到「未授权」 | allowlist 未含该用户/会话 → 回第 5 步 | §6.1 |
| 回复 `LLM 未配置` | `DEEPSEEK_API_KEY` 未设 → 回第 0 步 | §5.2 |
| 回复 `Worker 链路未建立` / `暂无 Worker 在线` | 起一个 Worker：`sekai-worker connect <router tcp 地址>`（默认 `127.0.0.1:7421`） | §2 |
| 回复 `系统繁忙` | 全局 4 路并发满，稍后重试即可 | §5.4 |
| 群里 @ 没反应、单聊正常 | 缺 `im:message.group_at_msg:readonly` 权限，或消息未真正 @ 到机器人 | §9 |

## 边界（主动告知用户）

入站支持**文本消息**与可选图片读取：默认 `SEKAI_FEISHU_IMAGE_INPUT=off`，开启后
可读取图片消息、富文本图文与引用回复图片（一层父消息），受单条 4 张、单张
10 MiB、合计 16 MiB 限制，图片仅内存处理不落盘、会话历史只存数量占位，且需
主 LLM 支持多模态与相应读取权限（设计文档 §4.6）。不支持卡片交互、经 HTTP
代理的连接、文件/语音/视频消息；配置 `SEKAI_IMAGE_*` 后可按用户要求**生成并
发送图片**（需 `im:resource` 上传权限），但不支持发送已有本地图片。同会话多轮
记忆默认开启：Router 在**内存**中按会话保留最近 `SEKAI_FEISHU_CONTEXT_TURNS`
轮（默认 8，0 关闭），进程重启清空、不落盘；其余后续方向见设计文档 §12。
