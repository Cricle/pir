# 远程：RPC、服务端、安全与手机中继

pir 有三个远程表面：

- `pir rpc` — stdin/stdout 上的 JSON Lines，供一个进程驱动一个 agent。
- `pir server` / `pir client` — 同一命令表面，走 framed CBOR，用于远程会话访问。
- `pir-phone-server` — 独立中继，把手机连接到 agent 进程，自身不执行任何东西。

## RPC

`pir rpc` 每行一个 JSON 对象输入，每行一个输出。线协议位于独立的
`pir-protocol` crate（`PROTOCOL_VERSION = 8`），在 `crate::protocol` 重导出。
字段名与缺失/null 语义与上游 pi 一致（camelCase）。

### 请求与响应

```json
{ "id": "<可选关联 id>", "type": "<命令>", ... }
```

```json
{ "type": "response", "command": "<命令>", "id": "<id>", "success": true, "data": { ... } }
{ "type": "response", "command": "<命令>", "id": "<id>", "success": false, "error": "..." }
```

`id` 会回显；没有 `id` 的请求产生不带 `id` 字段的响应。未知 `type` 返回错误，
但不会结束循环。命令没有返回值时省略 `data`。`prompt` 在运行开始**之前**确认，
所以响应行先于事件流。

### 命令

45 个命令分支，分组：

| 组 | 命令 |
|---|---|
| 会话生命周期 | `hello`、`list`、`create`、`attach`、`new_session`、`switch_session`、`fork`、`clone`、`get_fork_messages`、`set_session_name` |
| 运行 | `prompt`、`steer`、`follow_up`、`abort`、`compact`、`clear_queue` |
| 模型与思考 | `set_model`、`cycle_model`、`get_available_models`、`set_thinking_level`、`cycle_thinking_level`、`get_available_thinking_levels`、`set_steering_mode`、`set_follow_up_mode`、`set_auto_compaction`、`set_auto_retry`、`abort_retry` |
| Shell 与后台 | `bash`、`abort_bash`、`background_calls`、`abort_background`、`abort_all_background` |
| 检查与导出 | `get_state`、`get_session_stats`、`get_messages`、`get_entries`、`get_tree`、`get_last_assistant_text`、`get_commands`、`export_html` |

`extension_ui_response` 不是命令：它携带对话框回复，按 `id` 关联到挂起的
`ctx.ui` promise。未知 id 或没有附加扩展运行时会被静默丢弃。宿主发出
`extension_ui_request` 帧，`method` 为 `select`、`confirm`、`input`、`editor`、
`notify`、`set_editor_text`。

### 事件

`prompt` 之后，宿主在 stdout 上流式发送事件帧，与响应交错，用 `type` 区分：

- `message_update` — assistant 流式 delta：
  `{ type, turn, assistantMessageEvent, usage? }`。累积的 `partial` 镜像会从线上
  剥离。
- 其余 `agent_event_to_json` / `to_session_event_json` 形状遵循上游 camelCase
  名称，包括流事件的 `contentIndex` / `toolCall`。

`abort` 取消运行；同一命令表面支撑 TUI 与 server/client 传输。

## 服务端与客户端

`pir server` 需要 `PIR_SERVER_AUTH_TOKEN`。`pir client` 连接后打印远程会话数。
token 用常量时间比较，从不写日志，并在握手完成**之前**检查。

它提供认证，**不提供传输加密**。把 `PIR_SERVER_ADDRESS` 保持在 loopback 或私有
网络，或放在认证 TLS 代理/VPN 之后。

### `--allow-unauthenticated` 仅供本地开发

没有 token 时，**任何本地进程**都能创建会话、使用服务端的模型凭据、读写其工作
目录下的文件。loopback 绑定**不能**隔离其他本地用户。不要在共享主机上使用该
参数：它要求 `PIR_SERVER_AUTH_TOKEN` 未设置，所以设置 token 就是关闭它的方式。

### 限制

| 变量 | 用途 |
|---|---|
| `PIR_SERVER_ALLOWED_ROOTS` | 服务端可触碰的工作区根 |
| `PIR_SERVER_MAX_CONNECTIONS` | 并发连接数 |
| `PIR_SERVER_MAX_CONNECTION_BODY_BYTES` / `PIR_SERVER_MAX_REQUEST_BODY_BYTES` | body 上限 |
| `PIR_SERVER_MAX_SESSIONS` | 活动会话上限（默认 256） |
| `PIR_SERVER_MAX_SUBSCRIPTIONS` | 每连接 `pir.session` 订阅数（默认 64） |
| `PIR_SERVER_IDLE_TIMEOUT_SECS` | 握手后每次读取的空闲超时（默认 300） |

越界或畸形值保留默认值，不会 fail-open。

### 远程执行门控

| 变量 | 默认 | 作用 |
|---|---|---|
| `PIR_ALLOW_REMOTE_AGENT` | **开** | 远程客户端能否发送提示。设为 `false` 拒绝远程提示执行 |
| `PIR_ALLOW_REMOTE_BASH` | 关 | 关闭时 bash 工具从每个会话注册表排除，远程提示无法运行 shell |
| `PIR_ALLOW_PARALLEL_SIDE_EFFECTS` | 关 | 并行副作用工具调用门控 |

每个只接受 `true` 或 `1`；其他值（包括 `yes`、`on`、`2`）保持关闭——但
`PIR_ALLOW_REMOTE_AGENT` 未设置时默认开，所以拼错会禁用执行而不是启用。认证是
另一条轴：已认证但无法执行 agent 的客户端仍可读写会话状态。

## 安全模型

### 项目信任

项目作用域资源——`.pi/extensions`、`.pi/skills`、项目设置——受**信任门控**。
满足任一条件即受信任：

1. 命令行 `--approve` / `-a`，
2. 环境变量 `PIR_TRUST_PROJECT=1`，
3. `<agentDir>/trust.json` 中有记录的决定。

`--no-approve`（`-na`）强制本次运行走不受信任路径。设置 `defaultProjectTrust`
决定没有记录决定时的默认值。不受信任项目跳过项目作用域发现；用户作用域资源从不
门控。`AGENTS.md` / `CLAUDE.md` 加载是另一回事：由 `--no-context-files` 控制，
不受信任门控。

### 文件系统约束

- `read`、`write`、`edit` 会针对打开句柄重新确认约束，防止检查与使用之间的
  rename 逃逸工作区。
- spill 文件用 `create_new` 创建（不跟随符号链接，也不覆盖共享临时目录中预植的
  文件），Unix 上模式 `0600`，并会被清扫。Windows 上模式位不适用，所以 spill
  文件的私密性取决于临时目录。
- 对已公布 spill 路径（`Full output: <path>`）的工作区外豁免绑定到创建时的文件
  OS 身份，而不是文件名。
- 远程 `write` / `edit` 是原子的。
- 循环外 bash 命令会武装 `ShellTreeKill`，被杀命令不会留下孤儿子进程。
- `tools.commandTimeoutMs`（默认 120 秒）超时会杀掉进程树。设为 `0` 恢复上游的
  无默认超时行为。

### 凭据

保存在 `~/.pi/agent/auth.json`。Unix 上文件创建为 `0o600`、目录 `0o700`；
**Windows 没有等价 ACL**，文件继承普通用户 profile 权限。优先级：存储的 OAuth >
存储的 API key > 环境。token 从不写入会话记录，也不写日志；只有
`pir auth print-api-key` 会打印。

### 子代理与进程执行器

`router=process` 把每个任务作为子 `pir` 进程运行。父级的 provider 凭据通过
`PIR_SUBAGENT_API_KEY` 传递——是环境变量，不是 argv 秘密。`PIR_SUBAGENT_DEPTH`
跨进程边界携带嵌套深度，保证全局上限有效。

### 扩展限制

JS 扩展资源限制来自**全局** `extensionLimits` 与 `PI_EXT_*`；项目设置不能放宽。
普通 `--help` 从不执行扩展代码——只有 `--help-extensions` 会加载。

### 遥测

`enableAnalytics` 是**可选**（默认 `false`）。`enableInstallTelemetry` 默认
**开**，在 changelog 检测到更新后发送匿名版本与更新 ping；设为 `false` 关闭。
两者都不发送提示词、会话记录或文件内容。

## 手机中继

`pir-phone-server` 是 pi-phone 的中央信息代理。它不执行 agent、不运行工具、不读
用户文件。agent 会话留在用户自己的 `pir` 进程；服务端认证用户/设备、存储会话
元数据、转发命令/事件，并把一个会话扇出到多部手机。

```text
用户机器 A ── pir + pi-phone 插件 ── WSS /agent ─┐
用户机器 B ── pir + pi-phone 插件 ── WSS /agent ─┤   pir-phone-server
                                                  ├── users/devices/sessions
手机 PWA ─────────────── WSS /ws ─────────────────┘   静态 PWA
```

中继只存账号/设备/会话**元数据**（以及一小段最新状态行用于重连）。会话记录、快照、
工具输出与图片转发后即丢弃；服务端从不持久化会话内容。

### 快速开始

部署、设备配对与 agent 侧的 `phone-*` 命令都在 [`phone.md`](phone.md) 里——那是
一件「要做的事」，不是一份协议，放在一处才不会各说各话。下面只讲线协议：谁可以
和中继说话，用什么帧。

### 数据模型

- `users` — 账号；拥有设备、token 与会话元数据。
- `tokens` — PWA 用 `user` token，`pir` agent 用 `device` token。只存
  `SHA-256(token || pepper)`。
- `devices` — 每个 `pir` 安装一个；稳定 id 位于
  `<agent-dir>/phone-device.json`。
- `sessions` — 仅元数据：目录 id `deviceId:localSessionId`、label、kind、cwd、
  模型、思考等级、streaming/compacting 标志、消息数、在线状态。会话记录留在本地
  JSONL。

一个用户可有多个设备；一个设备可注册多个会话。插件注册活动父会话；启用手机会话池
时，每个 `active-session-N` 子会话作为并行目录行（每设备上限 16 个活动子会话）。

### HTTP API

| 方法 | 路径 | 认证 | 用途 |
|---|---|---|---|
| GET | `/`、`/index.html`、`/app/*`、`/styles.css`、`/shell.css`、`/app.js`、`/sw.js`、`/manifest.webmanifest`、`/icon.svg`、`/vendor/*` | 无 | PWA 静态文件，已嵌入二进制 |
| GET | `/api/health` | 无 | 版本/协议存活检查 |
| GET | `/api/metrics` | metrics token | 进程与中继计数；未配置时 404 |
| GET | `/api/version` | 无 | 协议版本 |
| GET | `/api/me` | 用户 | 当前用户 |
| GET | `/api/devices` | 用户 | 分页设备列表 |
| POST | `/api/devices` | 用户 | 创建设备 + token（只显示一次） |
| DELETE | `/api/devices/:id` | 用户 | 撤销设备并关闭其 agent socket |
| GET | `/api/sessions` | 用户 | 分页会话目录 |
| GET | `/api/sessions/:id` | 用户 | 会话元数据 |
| GET | `/api/sessions/:id/messages` | 用户 | 通过 agent 的 `get_messages` RPC 取更早消息 |
| GET | `/api/models?sessionId=` | 用户 | 通过 RPC 取会话模型 |
| GET | `/api/quota?sessionId=` | 用户 | 通过 `get_quota` 取配额；离线时 `{ "visible": false }` |
| DELETE | `/api/sessions/:id` | 用户 | 软删除目录元数据 |
| POST | `/api/auth/ws-ticket` | 用户 | 30 秒一次性 WebSocket ticket |

认证请求使用 `Authorization: Bearer <user-token>`。

### WebSocket 协议

**手机 PWA — `/ws`**：用
`Sec-WebSocket-Protocol: pi-phone.v1, bearer.<base64url(user-token)>` 认证，或用
`POST /api/auth/ws-ticket` 的一次性 ticket 经 `?ticket=...` 连接。启动帧是
`server/status` 与 `sessions/catalog`；`snapshot` 跟随 `session-select` 重同步，
而不是连接时。客户端消息类型为 `sessions/list`、`session-select`、
`session-parent-new`、`session-spawn`、`refresh`、`load-earlier-messages`、`rpc`、
`local-command`、`ping`。多部手机可订阅同一会话。

**Agent — `/agent`**：用 `Authorization: Bearer <device-token>` 认证，并发送带
`deviceId`、`deviceName`、`platform` 与 `sessions` 数组的 `hello` 帧。服务端 →
agent 帧为 `command`、`resync`、`ping`；agent → 服务端帧把手机信封包在 `frame`
消息里。服务端把客户端请求 id 改写为唯一 `forwardId` 转发，并在把响应路由回去时
恢复原 id。

### 配置

服务端参数与客户端侧 `PI_PHONE_*` 默认值都在
[`phone.md`](phone.md#配置) 里列表。对协议而言只需要知道这些：每个会话、设备与
agent 路由都要求 user 或 device token；PWA 外壳加上 `/api/health`、`/api/version`
是匿名的；`/api/metrics` 除非另外配置了 `PIR_PHONE_SERVER_METRICS_TOKEN`，否则关闭。

中继自己不做 TLS。公网部署在它前面放 Caddy、Nginx 或 Tailscale，CSP 也应该设在
那一层。

### 运维要点

- 服务端不存会话内容：只有元数据与最新一小段状态行。重连客户端向 agent 要新快照。
- 先面向单节点；协议为将来的 `nodeId`/共享总线留了位置，但未实现跨节点路由。
- 一个 `pir` 进程注册活动父会话加最多 16 个会话池子会话；任意 subagent 进程不是
  目录行。
- 数据目录含 `phone.redb` 与 `secret`。保持 secret 稳定——更换会让所有已发 token
  同时失效。

部署步骤、systemd 单元、基准 harness 与当前限制都在 [`phone.md`](phone.md) 里；
那些是运维内容，只留一份才不会两边打架。

## 另见

- [`phone.md`](phone.md) —— 部署中继、配对设备、用 PWA 驱动会话。
- [`cli.md`](cli.md) —— `pir rpc`、`pir server`、`pir client`。
- [`environment-variables.md`](environment-variables.md) —— 全部 `PIR_SERVER_*`
  与 `PIR_PHONE_*` 变量。
- [`extensions.md`](extensions.md) —— 通过 RPC 的扩展 UI 请求。
