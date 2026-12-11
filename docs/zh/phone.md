# 手机端：中继、插件与 PWA

pir 可以从手机上驱动。整套东西由三部分组成，其中只有一个是真的服务端：

```text
用户机器 A ── pir + phone 插件 ── WSS /agent ─┐
用户机器 B ── pir + phone 插件 ── WSS /agent ─┤   pir-phone-server
                                             ├── users / devices / sessions
手机 PWA ─────────────── WSS /ws ─────────────┘   静态 PWA
```

中继（`pir-phone-server`）**只是信息代理**。它从不执行智能体、不运行工具、不读
用户文件。会话留在你自己机器上的 `pir` 进程里；中继只负责认证用户与设备、保存
会话**元数据**、在手机与智能体之间转发帧。

- [为什么要中继，而不是端口映射](#为什么-中继而不是端口映射)
- [部署中继](#部署中继)
- [配对一台设备](#配对一台设备)
- [四个 `/phone-*` 命令](#四个-phone--命令)
- [PWA 能做什么](#pwa-能做什么)
- [会话池：一台设备上的多个活动会话](#会话池一台设备上的多个活动会话)
- [配置](#配置)
- [安全模型](#安全模型)
- [限制](#限制)
- [开发与基准](#开发与基准)

## 为什么要中继，而不是端口映射

是智能体**向外**连到中继，中继从不主动连你的机器。这一点让整套安排能在 NAT、
CGNAT 和一台会休眠的笔记本后面工作：想访问你会话的人只需要能访问一台公网主机，
你的机器不需要入站端口、不需要端口映射、也不需要 VPN。

这个选择的代价就是中继被允许存什么：元数据和每条会话一行简短状态，永远不存
transcript、快照、工具输出或图片——这些转发完就丢弃。手机重连后向智能体要一份
新快照，所以 `snapshot` 跟随的是 `session-select` 而不是连接建立。

## 部署中继

`pir-phone-server` 和 `pir` 在同一个发布压缩包里
（见 [`getting-started.md`](getting-started.md#安装)）。

```bash
# 1. 建数据目录：数据库、secret，以及一个引导用的 admin token。
pir-phone-server init --data-dir /var/lib/pir-phone

# 2. 建用户，以及给 PWA 用的 user token。只打印一次。
pir-phone-server user create alice --data-dir /var/lib/pir-phone
pir-phone-server token create --user alice --kind user --name phone \
  --data-dir /var/lib/pir-phone

# 3. 起服务。绑回环，TLS 交给前面的反向代理。
pir-phone-server serve --data-dir /var/lib/pir-phone \
  --listen 127.0.0.1:8787 --public-url https://phone.example.com
```

`init` 同时会建一个 `admin` 用户并打印它的 `user` token——如果你不想另建用户，
这就是第一个入口。重复跑 `init` 是安全的：它只报告已有的 admin id，不会再签
发任何东西。

公网部署时 TLS 不是可选项，而服务端自己不做 TLS。前面放 Caddy 或 Nginx：

```caddy
phone.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

systemd 单元：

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

数据目录里是 `phone.redb` 与 `secret`。**`secret` 必须保持稳定**——它是 token
哈希的 pepper，一旦换掉，所有已签发 token 同时失效。备份时停服务或做文件系统
快照；`redb` 不容忍直接拷贝一个正在写着的文件。

`--data-dir` 是全局参数：放在任何子命令前后都行。
`--allowed-origin`（可重复）在服务端自身来源之外追加允许的浏览器来源，作用于
CORS 和 WebSocket 的 `Origin` 校验。只有当 PWA 与中继不同源时才需要。

写脚本调用它之前值得知道两处粗糙的地方：`user list` 是个空壳，只打印一句指向
`/api/me` 的提示，并不列出用户；`token revoke` 是软标记（`revoked_at`）而不是
删除，记录仍留在数据库里。没有 `user delete`——撤销该用户的 token 是等价做法。

## 配对一台设备

**设备**是一次 `pir` 安装。**user token** 是 PWA 登录用的；**device token**
是智能体认证用的。两者不能互换。

```bash
pir-phone-server token create --user alice --kind device --name MacBook \
  --data-dir /var/lib/pir-phone
```

它会打印 token id、device id 和 token 本身——只打印一次。趁终端还没滚走先存好。

然后在那台机器上的 `pir` 会话里：

```text
/phone-start wss://phone.example.com <device-token> --device-name MacBook
```

智能体向 `/agent` 发起一条出站 WebSocket。如果这个 token 绑定的是通过 PWA 或
API 创立的设备，再加 `--device-id <device-id>`；未绑定的 device token 允许智能体
在首次 hello 时自己注册一个稳定 id，并写入 `<agent-dir>/phone-device.json`。

已有连接时 `/phone-start` 会拒绝执行。先 `/phone-stop`——它会把连接拆掉并关掉
会话池。

## 四个 `/phone-*` 命令

四个都是原生 Rust 命令：在 TUI 和 print 模式里都能用，不走 JS 扩展运行时。

| 命令 | 参数 | 作用 |
|---|---|---|
| `/phone-start` | `<ws(s)://server> [device-token] [--device-name NAME] [--device-id ID] [--no-reconnect]` | 连接中继。也接受 `--server=`、`--url=`、`--token=`、`--device-name=`、`--device-id=` |
| `/phone-stop` | 无 | 断开、停会话池、把设备标记为离线 |
| `/phone-status` | 无 | 一行连接状态 |
| `/phone-token` | 无 | 显示当前在用的 device token 与 device id |

`/phone-start` 按这个顺序解析参数：位置参数或带 flag 的参数，然后是环境变量
（`PI_PHONE_SERVER_URL`、`PI_PHONE_DEVICE_TOKEN` / `PI_PHONE_TOKEN`、
`PI_PHONE_DEVICE_NAME`、`PI_PHONE_DEVICE_ID`，见
[`environment-variables.md`](environment-variables.md)），最后是
`phone-device.json` 里的持久状态。缺 URL 或缺 token 会报错并说明原因，绝不会
悄悄什么都不做。

一个已经坑过人的解析细节：位置参数里的 token 槽位只在已解析的 token 仍为空时
才被消费，所以当 `PI_PHONE_DEVICE_TOKEN` 已经设置时，写在位置上的 token 会被
**静默丢弃**。如果你把 token 放在环境变量里，改用 `--token <token>` 传，不要
依赖位置。

`--no-reconnect` 关掉客户端自己的重连循环，适用于上面已经有一层 supervisor 在
负责重启的情况。

## PWA 能做什么

PWA 由中继在 `/` 提供——用手机浏览器打开服务地址，填 URL 和 user token，连接。
桌面端是常驻侧栏；手机端侧栏变成抽屉。设置、设备、会话、模型、思考层级与统计
是中间栏的页面而不是弹层，所以 transcript 始终只差一次返回键。

| 页面 | 作用 |
|---|---|
| Session | transcript、输入框、abort、steer、配额行、图片附件 |
| Settings | 账号、已连接设备、外观、思考输出是否显示 |
| Devices | 配对、查看、撤销设备；签发 device token |
| Sessions | 本项目的已保存会话、搜索、选择、删除元数据 |
| Models | 选择本会话的模型 |
| Thinking | 本会话的推理深度 |
| Commands | 已安装的命令、技能与提示词模板 |
| Session tree | 对话分支、fork、分支跳转 |

它发给智能体的就是本地客户端用的那套 JSON Lines RPC，外加一小批手机专属命令：

| 命令 | 作用 |
|---|---|
| `prompt` | 发送用户消息，可带图片与 `streaming_behavior`（`steer` / `followUp`） |
| `abort` | 中断当前这一轮 |
| `set_model` / `set_thinking_level` | 切换 provider/模型或推理层级 |
| `compact` | 压缩会话，可附带自定义指令 |
| `reload` | 重新加载扩展、技能、提示词与主题 |
| `get_session_stats` | token、成本与轮次统计 |
| `get_available_models` / `get_commands` | 填充模型页与命令页 |
| `fork` | 在某个 entry 处分叉 |
| `phone_get_tree` | 读取分支树 |
| `phone_list_sessions` | 列出会话，可选择包含子代理 |
| `new_session` / `switch_session` | 新建或切换会话 |
| `set_session_name` | 重命名当前会话 |
| `refresh` | 向智能体要一份新快照 |
| `load_earlier_messages` | 向前翻历史（每页最多 200 条） |
| `session-spawn` | 派生一个并行会话进程 |
| `session-select` | 把本客户端绑到某个 catalog 会话 |
| `session-parent-new` | 新建一个被镜像的父会话 |
| `extension_ui_response` | 回答一个待决的扩展对话框 |

智能体发来的扩展 UI 请求会被渲染成真正的对话框：`notify`、`select`、
`confirm`、`input`、`editor`、`setStatus`、`setTitle`、`setWidget`、
`setWorkingMessage`、`setWorkingVisible`、`setWorkingIndicator`、
`setHiddenThinkingLabel`、`setEditorText`、`setTheme`、`setFooter`、
`setHeader`。在紧凑外壳里没有视觉对应物的方法会被确认并忽略——智能体永远不会
卡在一个手机画不出来的对话框上。

自定义插件事件是 opt-in 的：插件必须列在 `PI_PHONE_CUSTOM_EVENTS` 里，只有以
`phone.custom.` 开头的名字会被转发，每帧上限 64 KiB，PWA 把接受的帧重新发成
DOM 的 `pi-phone-custom` 事件，并在 `state.customEvents` 里保留最近 100 条。

## 会话池：一台设备上的多个活动会话

带 phone 插件的 `pir` 进程会把它的活动父会话注册进 catalog。启用会话池时，每个
`active-session-N` 子会话也会作为并行的一行注册，每设备上限 16 个活动子会话。
选中某个子会话会更新同一份 catalog 订阅并把命令路由到那个子会话，所以一部手机
可以对一台机器维持几个互不相干的对话。

会话池在第一次 `/phone-start` 时惰性创建，由 `/phone-stop` 拆除。
`PI_PHONE_SESSION_POOL_EXECUTABLE` 可以让子会话用另一个二进制；每个子会话都被
标记 `PI_PHONE_CHILD`，好让空闲消息路径能区分池子进程与父会话。

任意的子代理进程**不是** catalog 行——只有活动父会话与池子会话是。

## 配置

服务端参数：

| 参数 | 默认值 | 作用 |
|---|---|---|
| `--data-dir` | `./pir-phone-data` | 数据库、secret、附属文件 |
| `--listen` | `127.0.0.1:8787` | HTTP/WS 绑定地址 |
| `--public-url` | 无 | PWA 与 `/api/health` 展示的规范地址 |
| `--allowed-origin` | 同源 | 额外允许的浏览器来源（可重复） |

环境变量：

| 变量 | 默认值 | 作用 |
|---|---|---|
| `PIR_PHONE_SERVER_PEPPER` | `<data-dir>/secret` | token 哈希 pepper，至少 32 个字符 |
| `PIR_PHONE_SERVER_METRICS_TOKEN` | 无 | `/api/metrics` 的独立 bearer token；不设即关闭 |
| `PIR_PHONE_SERVER_MAX_RESIDENT_SESSIONS` | `100000` | 内存中常驻的会话运行时数量；在线或有人订阅的会话永不驱逐 |
| `PIR_PHONE_SERVER_MAX_OUTBOUND_QUEUE_BYTES` | `16777216` | 单客户端出站队列上限 |
| `PIR_PHONE_SERVER_MAX_PENDING_COMMANDS` | `100000` | 等待智能体回复的命令数量上限 |
| `PI_PHONE_DEVICE_TOKEN` / `PI_PHONE_TOKEN` | 无 | `/phone-start` 的 device token 默认值（前者优先） |
| `PI_PHONE_DEVICE_NAME` | 主机名 | 设备名默认值 |
| `PI_PHONE_DEVICE_ID` | 自动生成 | 设备 id 默认值 |
| `PI_PHONE_CUSTOM_EVENTS` | 无 | 逗号分隔的 `phone.custom.*` 转发名单 |
| `PI_PHONE_SESSION_POOL_EXECUTABLE` | 当前二进制 | 会话池派生子会话所用的二进制 |

固定的内部上限，用于容量规划：20,000 条连接、每用户 10 台设备、每用户 500 个
会话、每会话 256 个客户端、8 MiB 的 WebSocket 消息、90 秒空闲超时。

## 安全模型

- **中继只是中继。**没有智能体、工具、shell 或文件系统执行。中继被攻破的影响面
  是元数据加上它能在传输中看到的东西——这就是为什么必须 TLS。
- **token 不透明且只存哈希。**只存 `SHA-256(token ‖ pepper)`；token 本身只打印
  一次，之后无法找回。
- **PWA 的 WebSocket 认证走 subprotocol header**，不走查询参数，所以 token 不会
  落进代理日志。另一条路是 `POST /api/auth/ws-ticket` 取一张 30 秒、一次性的票，
  再用 `?ticket=…` 连接。
- **跨源浏览器请求默认被拒**，除非来源被允许。
- **跨用户的 session id 返回 404**，且没有全局会话广播，所以光有 session id
  不构成能力。
- **配额按用户与客户端两侧执行**：有界队列、设备与会话数量上限、离线会话的空闲
  驱逐。
- 撤销一台设备会立刻关掉它的活动 agent socket，而不是等下一次心跳。
- 生产环境在反向代理上设 CSP。内置外壳已经转义 markdown 与原始 HTML，但 CSP 是
  唯一能覆盖「你还没犯的那个错误」的东西。

持有数据目录的运维人员能看到会话**元数据**，看不到 transcript。`secret` 是
token 信任的根：弄丢它是轮换事件，不是备份丢失。

## 限制

- 中继不存任何会话内容。离线会话只显示元数据；重连才是 transcript 恢复的方式。
- 目前只面向单节点。协议为将来的 `nodeId`/共享总线留了位置，但没有跨节点路由。
- 团队共享、计费、Web 管理后台不在本版本范围内。用户与 token 用 CLI 管理。
- `/api/quota` 代理本地智能体的 `get_quota` RPC，当智能体离线或 provider 没有配额
  面时返回 `{"visible": false}`。
- 一个 `pir` 进程注册它的活动父会话，外加最多 16 个池子会话。
- 旧的本地 HTTP 服务、内嵌资源与 Tailscale Serve 管理已被移除。插件现在只支持
  远程模式。

## 开发与基准

```bash
bash scripts/phone_server_check.sh

# mock agent：不需要 AgentSession 就能把 PWA 跑一遍。
cargo run -p pir-phone-server --example mock_agent -- \
  --server ws://127.0.0.1:8787 --token <device-token>

# 真实 AgentSession + phone 插件 + 中继 + PWA，配一个脚本化的本地模型。
cargo run --example phone_relay_demo --features phone
```

`phone_relay_demo` 会打印服务地址和一个 user token；打开地址、登录，然后用和
生产同一份 PWA 发一条 prompt。

负载与场景 harness 用固定计数和确定性 id，打印 Markdown 表外加每个场景一行
`BENCH_JSON`：

```bash
bash scripts/phone_server_bench.sh --iterations 5
bash scripts/phone_server_load.sh \
  --sessions 10000 --clients 100 --events 500 --iterations 20
```

参考数字与方法学在
[`archive/phone-server-performance.md`](archive/phone-server-performance.md)，
这里不重复，因为那些数字随主机变化。

## 另见

- [`remote.md`](remote.md) —— RPC 面、server/client 命令，以及包含项目信任与
  文件系统约束在内的完整安全模型。
- [`environment-variables.md`](environment-variables.md) —— 全部 `PI_PHONE_*`
  与 `PIR_PHONE_SERVER_*` 变量。
- [`builtins.md`](builtins.md) —— `phone` builtin 及其 cargo feature。
- [`cli.md`](cli.md) —— `pir rpc`、`pir server`、`pir client`。