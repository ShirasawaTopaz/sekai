# Sekai SDK 和 stdio IPC v1

插件可作为独立可执行文件发布。Rust 插件使用 `sekai-sdk`，其他语言可以直接实现下面的 stdio 协议。插件安装到已构建的宿主时需要本机用户信任。宿主的权限项控制工具、模型、面板与事件注册，进程使用本机用户的文件和网络权限。

## 构建示例

`examples/sekai-plugin` 是独立 Cargo 工作区。可以先构建宿主，再将模板和 `crate/sekai-sdk` 复制到任意目录，调整模板的 SDK 路径，并运行 `cargo build --locked`。把示例二进制复制到 `manifest.json` 同目录，Windows 上把清单的 `entry` 改为 `sekai-plugin-example.exe`。

打开 Console 的「插件」，填写清单绝对路径并授予清单中的能力。状态面板的操作调用同一插件的工具。创建工作区和会话后，选择 Example 模型并运行一轮。模型会发出工具调用，再用文本增量返回答案。

## 清单与生命周期

`sdk_version` 固定为 `1`。`scope` 取 `application`、`workspace` 或 `session`。应用插件随宿主启停，工作区和会话插件在相应工作区或会话第一次使用时激活。服务依赖会查找当前及上级作用域，按服务 ID、接口版本和所需能力匹配。`optional_services` 用于声明可选依赖。握手上下文提供可见服务、有效配置与权限。

Console 的「关闭工作区」回收工作区及所属会话的插件进程。API 也支持 `POST /api/sessions/{id}/close` 单独关闭会话作用域。运行中可先等待任务结束或请求取消。工作区和会话历史保存在 SQLite，再次选择时按需启动插件。

安装 API 可以传入 `config` 和按工作区 ID 索引的 `workspaces`。工作区条目可包含 `config` 与 `grants`。配置依次合并插件默认值、用户配置和工作区配置。应用插件有工作区覆盖时，宿主在该工作区启动独立实例以应用配置与缩减后的授权。v1 支持 `type`、`properties`、`required`、`additionalProperties`、`items` 和 `enum`。扩大权限通过受信安装或升级时提交的用户授权。宿主在活跃作用域验证候选进程之后切换，升级失败保留上一实例。撤销依赖时宿主关闭新调用入口并给在途调用最多 500 ms 排空。

## IPC

每个 UTF-8 JSON 对象占一行，以 LF 结束。单帧上限为 1 MiB。标准输出承载协议帧。宿主分配请求 ID，同一进程同时处理一个工具或模型请求。握手上限 3 秒，调用上限 30 秒，运行超时可进一步缩短调用预算。`timeout_ms` 表示调用的相对时间预算。

```jsonl
{"method":"hello","id":0,"version":1,"context":{"scope":"application","workspace_id":null,"session_id":null,"config":{},"services":[],"permissions":["tools"]}}
{"method":"ready","id":0,"version":1,"registration":{"tools":[{"id":"status","description":"Return status","input_schema":{"type":"object"},"side_effects":false}],"models":[],"panels":[]}}
{"method":"tool","id":1,"call":{"tool":"status","arguments":{},"context":{"workspace_id":"3","run_id":"14","call_id":"8b2","timeout_ms":30000}}}
{"method":"tool_result","id":1,"result":{"data":{"ready":true},"display":"Ready"}}
{"method":"cancel","id":1}
{"method":"shutdown"}
```

模型以 `model` 请求接收对话消息和工具目录，可提交零条或多条 `text` 增量，然后提交 `model_result`。结果携带模型名、可选完整文本、工具调用和用量。工具或模型错误使用带相同请求 ID 的 `error` 帧，其中 `error.code` 供调用端判断，`error.message` 供人阅读。订阅事件的插件通过 `event` 帧收到运行、工具、Worker 状态。取消使用原请求 ID，`shutdown` 结束进程。Rust runner 管理消息关联、协作取消和停用回调。

工具的模型调用名形如 `plugin_id__tool_id`。v1 外部注册开放只读工具。面板由标题、文本及指向已注册工具的操作组成，宿主按纯文本渲染。

## 调用其他插件的服务

提供方在 `provides` 中把只读工具 ID 声明为服务的 `capabilities`。调用方在 `requires` 或 `optional_services` 中声明服务 ID、版本以及需要调用的方法，并取得 `services` 授权。Rust 插件通过 `PluginContext::service` 获取服务描述，在 `call_with_services` 或 `model_with_services` 中调用 `ServiceClient::call`。

服务调用沿用当前工具或模型请求的 ID、工作区和剩余时间预算。每次调用等待同 ID 的 `service_reply` 后再提交原请求结果。宿主只转发一层服务调用。停用或关闭作用域后，新请求会收到相同请求 ID 下的错误结果。

```jsonl
{"method":"service_call","id":1,"call":{"service":"example-status","version":1,"method":"status","arguments":{}}}
{"method":"service_reply","id":1,"result":{"Ok":{"data":{"ready":true},"display":"Ready"}}}
{"method":"service_reply","id":1,"result":{"Err":{"code":"permission_denied","message":"service method unavailable"}}}
```
