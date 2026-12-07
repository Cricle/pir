# pi-phone 中央服务器

`pir-phone-server` 是 pi-phone 的中央**信息代理**。它
不执行 agent、不运行工具，也不读取用户文件。Agent session 保留在
用户自己的 `pir` 进程中；服务器认证用户/设备、存储 session
元数据、中继命令/事件，并将一个 session 分发给多部手机。

```text
user machine A ── pir + pi-phone plugin ── WSS /agent ─┐
user machine B ── pir + pi-phone plugin ── WSS /agent ─┤   pir-phone-server
                                                       ├── users/devices/sessions
phone PWA ─────────────── WSS /ws ─────────────────────┘   static PWA
```

中继只存储账户/设备/session 的**元数据**（以及一小段用于重连的最新
状态行）。转写、快照、工具输出与图像会被转发，然后丢弃；服务器从不持久化 session 内容。

## 快速开始

```bash
# 1. Initialize the data directory (creates the database and a secret).
pir-phone-server init --data-dir /var/lib/pir-phone

# 2. Create a user and a login token. The token is printed once.
pir-phone-server user create alice --data-dir /var/lib/pir-phone
pir-phone-server token create --user alice --kind user --name phone \
  --data-dir /var/lib/pir-phone

# 3. Start the server.
pir-phone-server serve --data-dir /var/lib/pir-phone \
  --listen 0.0.0.0:8787 --public-url https://phone.example.com
```

在手机浏览器中打开服务器 URL，输入服务器 URL 与用户
token，然后连接。对于设备，可在 PWA/API 中创建设备，或
创建一个设备 token：

```bash
pir-phone-server token create --user alice --kind device --name MacBook \
  --data-dir /var/lib/pir-phone
```

在用户机器上：

```text
/phone-start wss://phone.example.com <device-token> --device-name MacBook
```

该内置命令还注册了 `/phone-stop`（断开并停止 agent 侧
客户端）、`/phone-status`（单行连接状态）与 `/phone-token`
（显示/持久化设备 token）；四者都是原生 Rust 命令，因此在 TUI 与 print 模式下
运行，而非通过 JS 运行时。

如果 token 绑定到通过 API/PWA 创建的设备，请同时传入
`--device-id <device-id>`。未绑定的设备 token 允许 agent
在首次 hello 时注册自己的稳定设备 id。

agent 向 `/agent` 发起出站 WebSocket；服务器从不主动拨号
用户机器。

## 用户与设备模型

- `users` —— 账户；一个用户拥有 devices、tokens 与 session 元数据。
- `tokens` —— `user` token 用于 PWA，`device` token 用于 `pir` agent。只
  存储 `SHA-256(token || pepper)`。
- `devices` —— 每个 `pir` 安装一个。插件在 `<agent-dir>/phone-device.json` 中生成一个稳定的
  `device_id`。
- `sessions` —— 仅元数据：目录 id `deviceId:localSessionId`、label、
  kind、cwd、model、thinking level、streaming/compacting 标志、消息数、
  在线状态。转写保留在用户本地的 session JSONL 中。

一个用户可以有多台设备；一台设备可以注册多个 session。手机
插件注册活跃的父 session，并在手机 session 池
启用时，将每个 `active-session-N` 子 session 注册为一张并行目录行。选择
子 session 会更新同一份目录订阅，并将命令路由到该子 session。
每台设备的池上限为 16 个活跃子 session。

## PWA 布局

手机客户端是一个响应式应用外壳：桌面端有常驻侧边栏，
移动端为抽屉。侧边栏显示已登录用户、单行实时
session 行，以及已注册设备。Settings、devices、session controls、
models、thinking、saved sessions 与 stats 以中栏页面形式打开，
而非模态浮层。可选用浅色、深色与跟随系统外观；
thinking 输出可在 Settings 中隐藏。

## 能力、自定义事件与扩展 UI

agent hello 与 `server/status` 通告 `sessions`、`tools`、
`extension-ui.v2`、`custom-events.v1` 与 `session-pool`。PWA 保持
相同协议版本，并忽略未知帧。

自定义插件事件是可选且带命名空间的。插件必须列在
`PI_PHONE_CUSTOM_EVENTS` 中；只转发以 `phone.custom.` 开头的名称，
每帧上限为 64 KiB，PWA 将接受的帧重新发出
为 DOM `pi-phone-custom` 事件（`state.customEvents` 也保留最近 100 条）。

`extension_ui_request` 覆盖 `notify`、`select`、`confirm`、`input`、`editor`、
`setStatus`、`setTitle`、`setWidget`、`setWorkingMessage`、`setWorkingVisible`、
`setWorkingIndicator`、`setHiddenThinkingLabel`、`setEditorText`、`setTheme`、
`setFooter` 与 `setHeader`。没有视觉等价物的方法
会被紧凑的 Web 外壳确认并忽略。

## HTTP API

| 方法 | 路径 | 认证 | 用途 |
|---|---|---|---|
| GET | `/` `/assets/*` | none | PWA 静态文件 |
| GET | `/api/health` | none | 最小的版本/协议存活与 PWA 兼容字段；无中继计数器 |
| GET | `/api/metrics` | `PIR_PHONE_SERVER_METRICS_TOKEN` | 进程内存、registry 状态与中继计数器；除非配置了单独的 metrics token，否则禁用（404） |
| GET | `/api/version` | none | 协议版本 |
| GET | `/api/me` | user | 当前用户 |
| GET | `/api/devices?cursor=&offset=&limit=` | user | 用户的设备；limit 默认 50 / 最大 200，`nextCursor`/`hasMore` |
| POST | `/api/devices` | user | `{name, platform}` → device + device token（仅显示一次） |
| DELETE | `/api/devices/:id` | user | 吊销设备/tokens 并立即关闭其活跃 agent socket；对已吊销的自有 id 幂等 |
| GET | `/api/sessions?cursor=&limit=&q=&deviceId=` | user | 分页 session 目录 |
| GET | `/api/sessions/:id` | user | session 元数据 |
| GET | `/api/sessions/:id/messages?before=&limit=` | user | 通过 agent 的 `get_messages` RPC 获取更早的消息（limit 默认 60 / 最大 200） |
| GET | `/api/models?sessionId=` | user | 通过 RPC 获取该 session 的 models；回退到第一个在线 session；无在线 session 时为 `agent-offline` |
| GET | `/api/quota?sessionId=` | user | 通过 `get_quota` RPC 获取配额；agent 离线时为 `{ "visible": false }` |
| DELETE | `/api/sessions/:id` | user | 软删除目录元数据（本地文件不受影响） |
| POST | `/api/auth/ws-ticket` | user | 30 秒一次性 WebSocket ticket |

已认证请求使用 `Authorization: Bearer <user-token>`。

## WebSocket 协议

### 手机 PWA — `/ws`

使用 `Sec-WebSocket-Protocol` 头认证：

```text
Sec-WebSocket-Protocol: pi-phone.v1, bearer.<base64url(user-token)>
```

或者，从 `POST /api/auth/ws-ticket` 获取一次性 ticket，并用
`?ticket=...` 连接。

服务器发送启动 `server/status` 与 `sessions/catalog` 帧（中继
不缓存转写，因此 `snapshot` 跟随一次 `session-select` 重新同步，而非连接时发送）。客户端消息是现有的 phone envelope：
`sessions/list`、`session-select`、`refresh`、`load-earlier-messages`、`rpc`、
`local-command`、`ping`。Session 帧是现有的 `snapshot`/`rpc`
形状，外加：

- `sessions/selected`
- `server/device-offline`
- `server/session-gone`
- `server/ping` / `server/pong`
- `server/error`（`{code,message}`；例如 `no-session`、`session-not-found`、
  `unknown-message`、`invalid-json`、`agent-offline`）

`server/resync-required` 在独立服务器中有文档记录，但
中央中继没有其发送方；视为未实现。

目录行始终携带 `sessionId`、`hasPendingUiRequest` 与
`lastActivityAt`（epoch ms）。最后一项回退到中继
`updatedAt`；当 agent 未报告时，`hasPendingUiRequest` 默认为 `false`
（原生父行目前报告 `false`，池子项
报告其真实值）。启动 `server/status` 包含 `host`、`port` 与
一个空的 `pendingMessages`；`theme` 是可选的，中继不发送。
`controlOwner` 在中继帧中为 `"server"`，在 agent
状态帧中为 `"cli"`/`"phone"`。

多部手机可以订阅同一 session。

### Agent — `/agent`

使用 `Authorization: Bearer <device-token>` 认证并发送 hello：

```json
{
  "type": "hello",
  "version": 1,
  "deviceId": "dev-uuid",
  "deviceName": "MacBook-Pro",
  "platform": "darwin-arm64",
  "sessions": [
    {
      "id": "parent-session",
      "label": "pir · ~/work",
      "kind": "parent",
      "cwd": "/Users/me/work",
      "model": { "provider": "anthropic", "id": "claude-sonnet-4" },
      "thinkingLevel": "medium",
      "isStreaming": false,
      "messageCount": 42
    }
  ]
}
```

服务器 → agent：

```json
{ "type": "command", "sessionId": "parent-session", "forwardId": "f-42", "line": "{...}" }
{ "type": "resync", "sessionId": "parent-session", "reason": "client-joined" }
{ "type": "ping" }
```

Agent → 服务器帧包装现有 phone envelope：

```json
{ "type": "frame", "sessionId": "parent-session", "payload": { "channel": "rpc", "payload": { ... } } }
```

服务器将客户端请求 id 重写为唯一的 `forwardId`，转发
命令，并在将 agent 响应路由回原发手机时恢复原始 id。例外：`extension_ui_response` 保留其 `id`（它
在 session 内定位待处理对话框）；中继改为通过 envelope 层级的 `requestId` 关联该
命令。非响应帧会分发到该 session 的每个订阅者。元数据变更以
`session-upsert` / `session-remove` 发送。

## 配置

| 变量 / 标志 | 默认值 | 用途 |
|---|---|---|
| `--data-dir` | `./pir-phone-data` | 数据库、密钥与未来的 sidecars |
| `--listen` | `127.0.0.1:8787` | HTTP/WS 绑定地址 |
| `--public-url` | none | 在 PWA/health 中显示的规范 URL |
| `--allowed-origin` | same-origin | 用于 CORS 与 WebSocket Origin 检查的额外浏览器源（可重复） |
| `PIR_PHONE_SERVER_PEPPER` | `<data-dir>/secret` | token 哈希 pepper（通过重新签发 tokens 轮换） |
| `PIR_PHONE_SERVER_METRICS_TOKEN` | none | 全局 `/api/metrics` 端点的单独 bearer token；不要与普通用户 token 混用 |
| `PIR_PHONE_SERVER_MAX_RESIDENT_SESSIONS` | `100000` | 常驻 session 运行时的高水位；`0` 禁用驱逐。只有离线、无订阅的 session 会被驱逐；在线 session 保持常驻，目录页从 redb 填充 |
| `PIR_PHONE_SERVER_URL` | none | 插件默认服务器 URL |
| `PIR_PHONE_DEVICE_TOKEN` | none | 插件设备 token |
| `PIR_PHONE_DEVICE_NAME` | hostname | 插件设备名 |
| `PIR_PHONE_DEVICE_ID` | generated | 插件设备 id |
| `PI_PHONE_CUSTOM_EVENTS` | none | 逗号分隔的可选 `phone.custom.*` 事件名；每个最大 64 KiB |
| `PI_PHONE_SESSION_POOL_EXECUTABLE` | current `pir` binary | 覆盖手机 session 池使用的子二进制 |

每条 session/device/agent 路由都要求用户或设备 token（PWA 外壳与 `/api/health`、`/api/version` 匿名；除非配置了单独的 `PIR_PHONE_SERVER_METRICS_TOKEN`，否则 `/api/metrics` 处于禁用状态）。任何公开
部署都应使用 TLS；可以将其置于 Caddy/Nginx/Tailscale 之后，或在未来版本中
由进程终止 TLS。

## 部署

Caddy 示例：

```caddy
phone.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

systemd unit：

```ini
[Unit]
Description=pir-phone-server
After=network.target

[Service]
User=pir-phone
ExecStart=/usr/local/bin/pir-phone-server serve --data-dir /var/lib/pir-phone \
  --listen 127.0.0.1:8787 --public-url https://phone.example.com
Environment=RUST_LOG=info
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
```

redb 备份：停止服务或使用文件系统快照；数据
目录包含 `phone.redb` 与 `secret`。保持该 secret 稳定 —— 更改
它会使每一个已签发的 token 失效。

## 安全说明

- 服务器只是中继：不执行 agent、工具、shell 或文件系统。
- Token 是高熵不透明字符串；只存储哈希。
- PWA WebSocket 认证使用子协议头，而非查询参数。
- 跨源浏览器请求会被拒绝，除非显式允许。
- 强制执行每用户 device/session 配额与每客户端有界队列。
- 跨用户 session id 返回 404；没有全局 session 广播。
- 生产环境应由反向代理设置 PWA CSP；内置外壳
  已转义 markdown 与原始 HTML。

## 开发

```bash
bash scripts/phone_server_check.sh

# Mock agent (no AgentSession)
cargo run -p pir-phone-server --example mock_agent -- \
  --server ws://127.0.0.1:8787 --token <device-token>

# Real AgentSession + phone plugin + relay + PWA, with a scripted local model
cargo run --example phone_relay_demo --features phone
```

`phone_relay_demo` 会打印服务器 URL 与用户 token；打开该 URL、
登录，并通过与生产相同的 PWA 发送提示。

### 可重复基准

```bash
bash scripts/phone_server_bench.sh --iterations 5   # scenario harness
bash scripts/phone_server_load.sh \
  --sessions 10000 --clients 100 --events 500 --iterations 20
```

两个 harness 都使用固定计数与确定性 ID；它们打印一张 Markdown
表，外加每个场景一行 `BENCH_JSON`。参考数字 —— 1 万与
100 万 session 目录百分位、100 客户端分发吞吐、RSS/CPU，以及
遗留场景表 —— 连同方法论与注意事项，位于
[`phone-server-performance.md`](../phone-server-performance.md)，不在此重述。使用 release profile
以获得可跨机器比较的数字。

压力场景位于 `crates/pi-phone-server/tests/stress_scenarios.rs`
并在 `scripts/phone_server_check.sh` 下运行。

`mock_agent` 示例注册一个 session，并用预设回复回答提示，
适用于在没有真实 agent 的情况下演练 PWA。

## 当前限制

- 服务器不存储 session 内容：只有元数据加最新的一小段
  状态行。重连的客户端向 agent 索取新的快照。离线
  session 只显示元数据。
- 首先面向单节点。协议为未来的
  `nodeId`/共享总线层预留了空间，但未实现跨节点路由。
- 团队共享、计费与 Web 管理控制台不在本版本范围内；
  用户/tokens 通过 CLI 管理。
- `/api/quota` 代理本地 agent 的 `get_quota` RPC；当 agent 离线或 provider 没有配额
  表面时，它返回
  `visible: false`。
- 一个 `pir` 进程注册其活跃父 session 以及最多 16 个
  `SessionPool` 子 session；任意 subagent 进程不是目录行。
- 遗留的本地 HTTP 服务器、内嵌资源、Tailscale Serve 管理
  与运行时状态文件已被移除；插件现在仅支持远程。
