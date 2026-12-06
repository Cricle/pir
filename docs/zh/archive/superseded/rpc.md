# RPC 模式

`pir rpc` 在 stdin/stdout 上使用 JSON Lines：一行输入一个 JSON 对象，
一行输出一个。实现：
`crates/pir-core/src/coding_agent/rpc.rs`；协议版本 8
（`crates/pir-protocol/src/schemas/mod.rs`，`PROTOCOL_VERSION`——线
协议位于独立的 `pir-protocol` crate 中，在
`crate::protocol` 重新导出）。

分帧、字段名以及缺失/null 语义与上游 pi 一致
（camelCase）。`pir server` / `pir client` 在同样的命令表面上使用分帧的 CBOR，
而非 JSON Lines——见 [`cli.md`](../../cli.md)。

## 请求形状

每个请求行是：

```json
{ "id": "<optional correlation id>", "type": "<command>", ... }
```

`id` 会在响应中被回显；没有 `id` 的请求产生的响应不含 `id` 字段。
未知的 `type` 会以错误响应，且不会结束循环。

## 响应

```json
{ "type": "response", "command": "<command>", "id": "<id>", "success": true, "data": { ... } }
{ "type": "response", "command": "<command>", "id": "<id>", "success": false, "error": "..." }
```

`type` 始终是 `"response"`，`command` 重复请求的 `type`，而
当命令不返回任何内容时会省略 `data`。`prompt` 比较特殊：它的
确认在运行开始**之前**写出，因此响应行
先于事件流。

## 命令

45 个命令分支。按组划分：

### Session 生命周期

| 命令 | 用途 |
|---|---|
| `hello` | 版本握手；返回 `{ version, protocol: "pir-rpc-jsonl" }` |
| `list` | 列出 session |
| `create` | 创建一个 session |
| `attach` | 附加到某个 session（后续命令对它生效） |
| `new_session` | 启动一个全新的 session |
| `switch_session` | 切换到另一个 session |
| `fork` | 在某个条目处 fork |
| `clone` | 克隆当前 session |
| `get_fork_messages` | 可作为 fork 点的消息 |
| `set_session_name` | 重命名 session |

### 运行 agent

| 命令 | 用途 |
|---|---|
| `prompt` | 运行一轮（确认先于事件流） |
| `steer` | 注入 steering 输入 |
| `follow_up` | 排队一条 follow-up |
| `abort` | 取消当前运行 |
| `compact` | 强制 compaction |
| `clear_queue` | 丢弃排队的 steering/follow-up 输入 |

### 模型与思考

| 命令 | 用途 |
|---|---|
| `set_model` / `cycle_model` | 选择模型 |
| `get_available_models` | 列出可选模型 |
| `set_thinking_level` / `cycle_thinking_level` | 选择思考等级 |
| `get_available_thinking_levels` | 列出该模型的等级 |
| `set_steering_mode` / `set_follow_up_mode` | `one-at-a-time` 与 `all` |
| `set_auto_compaction` / `set_auto_retry` / `abort_retry` | 运行时开关 |

### Shell 与后台工作

| 命令 | 用途 |
|---|---|
| `bash` / `abort_bash` | 在循环外运行/中止 shell 命令 |
| `background_calls` / `abort_background` / `abort_all_background` | 检查并取消后台工具调用 |

### 检查与导出

| 命令 | 用途 |
|---|---|
| `get_state` | 当前 session/agent 状态 |
| `get_session_stats` | token/用量统计 |
| `get_messages` | transcript |
| `get_entries` / `get_tree` | 原始条目 / session 树 |
| `get_last_assistant_text` | 最后一条 assistant 消息 |
| `get_commands` | 已注册的斜杠命令 |
| `export_html` | 将 session 渲染为 HTML |

## 扩展 UI 桥

`extension_ui_response` 不是命令：它携带对话框回复，并通过
`id` 关联回待处理的 `ctx.ui` promise。未知 id，或未附加
extension 运行时，会被静默丢弃（与上游一致）。

宿主发出 `extension_ui_request` 帧，`method` 值为
`select`、`confirm`、`input`、`editor`、`notify` 和 `set_editor_text`。

## 事件

在 `prompt` 之后，宿主在同一个 stdout 上流式发送事件帧，与响应
交错，并以 `type` 区分：

- `message_update`——一个 assistant 流增量：`{ type, turn,
  assistantMessageEvent, usage? }`。累积的 `partial` 镜像会从
  线路上剥离。
- 其余 `agent_event_to_json` / `to_session_event_json` 帧形状
  （message-end、工具开始/结束、session 事件）遵循上游的 camelCase
  名称——包括流事件上的 `contentIndex`/`toolCall`——见
  `crates/pir-core/src/coding_agent/json.rs`。

## 说明

- facade 保留历史的 `pir::coding_agent::rpc` 路径。
- `abort` 取消运行；同一命令表面支撑 TUI 和
  server/client 传输。
- 扩展对话框需要一个带有 extension 运行时的已附加 session；两者皆无的
  回复会被丢弃，而不是报错。
