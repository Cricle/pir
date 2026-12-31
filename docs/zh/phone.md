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
- [与 pi 的兼容性](#与-pi-的兼容性)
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

# 3. 起服务。默认绑 0.0.0.0:9989，同一局域网里的手机可直接访问；
#    --listen 可覆盖。
pir-phone-server serve --data-dir /var/lib/pir-phone --listen 0.0.0.0:9989
```

启动时服务端会打印实际绑定地址；绑通配地址时还会打印回环地址和局域网 URL，
不会把 `0.0.0.0` 本身当作 URL 展示。

`init` 同时会建一个 `admin` 用户并打印它的 `user` token——如果你不想另建用户，
这就是第一个入口。重复跑 `init` 是安全的：它只报告已有的 admin id，不会再签
发任何东西。

公网部署应改为绑回环，TLS 交给前面的反向代理。TLS 不是可选项，而服务端自己
不做 TLS。前面放 Caddy 或 Nginx：

```bash
pir-phone-server serve --data-dir /var/lib/pir-phone \
  --listen 127.0.0.1:8787 --public-url https://phone.example.com
```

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

写脚本调用它之前值得知道两点行为：`user list` 会按创建顺序列出全部账号
（`id  username  displayName  createdAt  disabled`）；`token revoke` 是软标记
（`revoked_at`）而不是删除，记录仍留在数据库里。没有 `user delete`——撤销该
用户的 token 是等价做法。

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
PWA 的 **Devices** 页面会为新 token 打印完整的
`/phone-start <server> <token> --device-id <id>` 命令；漏掉 `--device-id` 时中继会以
`device-mismatch` 拒绝 hello，设备永远不会上线。

已有连接时 `/phone-start` 会拒绝执行。先 `/phone-stop`——它会把连接拆掉并关掉
会话池。

## 四个 `/phone-*` 命令

四个都是原生 Rust 命令：在 TUI 和 print 模式里都能用，不走 JS 扩展运行时。

| 命令 | 参数 | 作用 |
|---|---|---|
| `/phone-start` | `<ws(s)://server> [device-token] [--device-name NAME] [--device-id ID] [--workspace DIR]… [--no-reconnect]` | 连接中继。也接受 `--server=`、`--url=`、`--token=`、`--device-name=`、`--device-id=`、`--workspace=`/`--cwd=` |
| `/phone-stop` | 无 | 断开、停会话池、把设备标记为离线 |
| `/phone-status` | 无 | 一行连接状态 |
| `/phone-token` | 无 | 显示当前在用的 device token 与 device id |

`/phone-start` 按这个顺序解析参数：参数，然后是环境变量
（`PI_PHONE_SERVER_URL`、`PI_PHONE_DEVICE_TOKEN` / `PI_PHONE_TOKEN`、
`PI_PHONE_DEVICE_NAME`、`PI_PHONE_DEVICE_ID`，见
[`environment-variables.md`](environment-variables.md)），最后是
`phone-device.json` 里的持久状态。两种参数写法都算：`--token <value>` /
`--token=<value>` 以及直接写在位置上的 token。位置上的 token 会**覆盖**从环境
继承来的 token；两种写法同时给出时以靠后的为准。缺 URL 或缺 token 会报错并说明
原因，绝不会悄悄什么都不做。

`--no-reconnect` 关掉客户端自己的重连循环，适用于上面已经有一层 supervisor 在
负责重启的情况。

`--workspace <dir>` 向手机额外公布项目目录（可重复；相对路径按进程工作目录解析，
而进程工作目录始终作为默认工作区第一个公布）。PWA 的 **New session** 页面会列出
这些目录；在该页面启动的新会话会以所选目录为 `cwd` 派生一个并行 `pir --mode rpc`
子会话。手机也可以通过智能体的 `phone_browse_dirs` 命令浏览目录（返回
`{ "dirs": [...], "path": "...", "parent": "..." }`）。

## PWA 能做什么

PWA 由中继在 `/` 提供——用手机浏览器打开服务地址，填 URL 和 user token，连接。
桌面端是常驻侧栏；手机端侧栏变成抽屉。设置、设备、会话、统计与会话树是中间栏
的页面而不是弹层；模型/思考选择器和会话切换器分别锚定在输入框与顶栏上，所以
transcript 始终只差一次点击。代码块带语法高亮与复制按钮，工具输出保留 ANSI
颜色，消息也都有复制操作。

| 页面 | 作用 |
|---|---|
| Session | transcript、输入框、abort、steer、配额行、图片附件（粘贴/拖拽/相册/相机）、全文搜索、从 Actions 导出完整 Markdown/JSON |
| Tasks | 跨设备的实时会话，按紧急程度排序（待输入 → 工作中 → 压缩中 → 空闲） |
| Approvals | 各会话待处理的弹窗请求，以及 Plan/worker 审批卡；显示任务清单、验证命令、创建时间和可选的拒绝反馈 |
| New session | 选择工作区目录（可浏览目录）、模型与模式，在该目录启动并行会话 |
| Settings | 账号、已连接设备、外观、思考输出是否显示、CLI 专用命令是否显示、系统通知与 Web Push |
| Devices | 配对、查看、撤销设备；签发 device token 并给出可直接复制的 `/phone-start … --device-id …` 命令 |
| Sessions | 在线会话与本项目已保存会话、搜索、选择、真正删除已保存会话文件（优先进回收站、两步确认）、删除在线会话的中继元数据（点顶栏标题也可打开快速切换） |
| Review | 把对话里所有 `edit`/`write` 工具调用按文件聚合成 diff，带增删行数与跳转到消息 |
| Background | 实时后台工具调用、状态与中止操作；随 `background_tool_end` 更新 |
| Models | 选择本会话的模型与思考层级：点输入框下方的模型标签弹出按 provider 分组、可搜索的浮层（整页选择器已移除） |
| Mode | 选择本会话的模式（`/mode`） |
| Thinking | 本会话的推理深度（同一个模型浮层底部的 chips） |
| Commands | 已安装的命令、技能与提示词模板；桌面专用的 `/phone-*` 桥接命令与本地 CLI 别名默认隐藏，可在 Settings → CLI 专用命令打开。`/plan status`、`/foreman status`、`/check`、`/help` 等非 JSON 输出会打开 Command result 页。 |
| Session tree | 对话分支、fork、分支跳转 |

它发给智能体的就是本地客户端用的那套 JSON Lines RPC，外加一小批手机专属命令：

侧栏的 **Activity** 区块会带上实时计数链接到 Tasks 与 Approvals。智能体有阻塞
弹窗等待时，catalog 行会附带精简的 `pendingUiRequest` 摘要（`id`、`method`、
`title`、`message`、`options`），因此手机重连前到达的请求也能在收件箱里查看并
回答。**系统通知** 需在 Settings 中开启，在会话开始等待输入或后台任务结束工作
时触发。

| 命令 | 作用 |
|---|---|
| `prompt` | 发送用户消息，可带图片与 `streaming_behavior`（`steer` / `followUp`） |
| `abort` | 中断当前这一轮 |
| `set_model` / `set_thinking_level` | 切换 provider/模型或推理层级 |
| `compact` | 压缩会话，可附带自定义指令 |
| `reload` | 重新加载扩展、技能、提示词与主题 |
| `get_session_stats` | token、成本与轮次统计 |
| `get_available_models` / `get_commands` | 填充模型页与命令页（选中会话后才拉取模型；未连接时页面会说明状态而不是一直转圈） |
| `slash-command` | 执行插件斜杠命令；PWA 用 `/mode --json` 列出模式、`/mode <label>` 切换模式 |
| `fork` | 在某个 entry 处分叉 |
| `phone_get_tree` | 读取分支树 |
| `phone_list_sessions` | 列出会话，可选择包含子代理 |
| `phone_delete_saved_session` | 删除一个已保存会话文件（`path`），优先进回收站；拒绝当前会话、会话目录之外的路径与运行中的池子会话文件 |
| `new_session` / `switch_session` | 新建或切换会话 |
| `set_session_name` | 重命名当前会话 |
| `refresh` | 向智能体要一份新快照 |
| `load_earlier_messages` | 向前翻历史（每页最多 200 条） |
| `session-spawn` | 派生一个并行会话进程（可带 `workspace` / `cwd`） |
| `session-select` | 把本客户端绑到某个 catalog 会话 |
| `session-parent-new` | 新建一个被镜像的父会话 |
| `phone_browse_dirs` | 列出目录下的子文件夹，供工作区选择器使用 |
| `phone_read_file` / `phone_list_dir` | 读取文件（有行数/字节上限）或列出会话工作区内的目录；工作区之外的路径会被拒绝 |
| `bash` / `abort_bash` | 运行用户 shell 命令（走 `!` 路径：钩子、写入 transcript、流式输出）或停止它 |
| `background_calls` / `abort_background` / `abort_all_background` | 列出或中止正在进行的后台工具调用 |
| `cycle_model` / `cycle_thinking_level` | 切到下一个模型 / 推理层级 |
| `set_steering_mode` / `set_follow_up_mode` | 队列模式（`all` / `one-at-a-time`） |
| `set_auto_compaction` / `set_auto_retry` / `abort_retry` | 开关自动压缩 / 自动重试，取消重试等待 |
| `extension_ui_response` | 回答一个待决的扩展对话框（JS 或原生均可，按 id） |

智能体发来的扩展 UI 请求会被渲染成真正的对话框：`notify`、`select`、
`confirm`、`input`、`editor`、`setStatus`、`setTitle`、`setWidget`、
`setWorkingMessage`、`setWorkingVisible`、`setWorkingIndicator`、
`setHiddenThinkingLabel`、`setEditorText`、`setTheme`、`setFooter`、
`setHeader`。在紧凑外壳里没有视觉对应物的方法会被确认并忽略——智能体永远不会
卡在一个手机画不出来的对话框上。

自定义插件事件是 opt-in 的：插件必须列在 `PI_PHONE_CUSTOM_EVENTS` 里，只有以
`phone.custom.` 开头的名字会被转发，每帧上限 64 KiB，PWA 把接受的帧重新发成
DOM 的 `pi-phone-custom` 事件，并在 `state.customEvents` 里保留最近 100 条。

## 弱网、重放与离线消息

中继给除 cached status 外的每一帧广播会话帧（status、snapshot、agent 事件）加上顶层
`seq` 与 `epoch`。cached status 是按 epoch 作用域缓存的例外：它不带 `seq`/`epoch`，
也不进入 replay 游标。PWA 按会话把最新游标存进 `localStorage`，手动选择和 catalog 驱动的自动重连都在 `session-select`
里带上 `afterSeq` + `epoch`。如果 agent 代次仍匹配、缺口还在每会话环形缓冲
（256 帧 / 2 MiB）内，中继会先补发缺失帧，再走正常的 resync 快照；否则返回
`server/error` code `resume-gap`，PWA 清掉游标并刷新。响应帧仍然只回请求方，
不进入重放。PWA 会丢弃不新于游标的重复/旧 `seq`，而权威快照是替换而不是追加
transcript，所以重放不会把同一条消息渲染两次。环形缓冲只在内存里；中继重启后
回退为全新快照。`/api/metrics` 提供 `replayedFrames` / `replayGaps` /
`frameReorderDropped` 与 push 计数，供运维观察。

断线时提交的 prompt 不会丢失，也不会自动重发，而是变成 **Pending offline**
chip。它按会话存在 `localStorage`（`pi-phone-offline:<sessionId>`），刷新页面
仍在；重连后需要用户点 chip 上的 **Send**（或点 `×` 丢弃）才会发送，避免弱网
把同一条 prompt 执行两次。带附件、steer 与远程斜杠命令不走这个队列，仍保留在
普通草稿里。

**Web Push**（Settings → 通知）是可选项，且没有账号系统：PWA 用自己的 user
token 取中继的 VAPID 公钥，在浏览器 push 服务订阅，再把订阅 POST 到
`/api/push/subscribe`。中继通过 RFC 8291 `aes128gcm` 推送 "Reply ready"、
"Approval needed" 与 "Background task finished"；订阅 endpoint/密钥按用户存
在中继数据库里，API 不会返回它们。push 服务返回 404/410 时会自动删除订阅。
`GET /api/push/vapid` 返回 `{enabled, publicKey}`；
`GET /api/push/subscriptions` 返回数量与最近错误。如果浏览器拒绝通知权限或没有
`PushManager`，PWA 保留本地通知并显示 unsupported/denied 状态，不会假装 push
已启用。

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
| `--listen` | `0.0.0.0:9989` | HTTP/WS 绑定地址 |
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
| `PIR_PHONE_VAPID_PRIVATE_KEY` | `<data-dir>/vapid.json` | Web Push VAPID 私钥（base64url P-256 标量）；首次启动自动生成 |
| `PIR_PHONE_VAPID_SUBJECT` | `mailto:admin@localhost` | 发送给推送服务的 VAPID `sub` 声明 |
| `PI_PHONE_SERVER_URL` | 无 | `/phone-start` 的 server URL 默认值 |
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
- `/agent` 中继协议只有 pir 的原生 `phone` builtin 实现。上游 `pi`（Node）没有
  中继 agent 客户端，所以原版 `pi` 进程不能 `/phone-start` 到
  `pir-phone-server`——见[与 pi 的兼容性](#与-pi-的兼容性)。

## 与 pi 的兼容性

手机这套东西跨三层兼容，而三层对上游 `pi` 的覆盖并不相同：

- **数据与 RPC：兼容。** 会话文件是与 `pi` 相同的 version-3 JSONL，中继转发的是
  pi 风格的 camelCase JSON-lines RPC（`prompt`、`compact`、`fork`、
  `extension_ui_response` 等）。PWA 最初从上游
  `@malinamnam/pi-phone@0.0.13` 的 `public/` 目录移植，然后为中央中继做了扩展；
  来源记录在 `clients/pi-phone-pwa/PROTOCOL.md`。
- **Agent 协议：仅 pir。** `/agent` 握手（hello / frame / command / resync）由
  `crates/pir-core/src/plugins/builtin/phone/remote.rs` 实现。上游 `pi` 没有中继
  agent 客户端；上游 JS 包 `@malinamnam/pi-phone` 是另一种设计——本地 HTTP/WS
  服务端扩展，而不是 `/agent` 客户端。
- **包策略：JS 包默认禁用且被原生屏蔽。** pir 把 `@malinamnam/pi-phone` 列入
  `DEFAULT_DISABLED_PACKAGE_NAMES`（`crates/pir-core/src/plugins/loader.rs`），
  且原生 `phone` builtin 在加载计划里时 JS 条目会被丢弃
  （`NATIVE_PRECEDENCE`），因此两个 phone server 不可能同时运行。

实际结论：**`pir-phone-server` 目前是 pir 到手机的中继。** 要让上游 `pi` 接进来，
需要另写一个 TypeScript 扩展，把 pi 的 RPC 面适配到 `/agent` 帧协议；本仓库没有
这个客户端，也不在本文范围内。

## 开发与基准

```bash
bash scripts/phone_server_check.sh

# mock agent：不需要 AgentSession 就能把 PWA 跑一遍。
cargo run -p pir-phone-server --example mock_agent -- \
  --server ws://127.0.0.1:9989 --token <device-token>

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

运行上述脚本即可得到参考数字与方法学；
这里不重复，因为那些数字随主机变化。

## 另见

- [`remote.md`](remote.md) —— RPC 面、server/client 命令，以及包含项目信任与
  文件系统约束在内的完整安全模型。
- [`environment-variables.md`](environment-variables.md) —— 全部 `PI_PHONE_*`
  与 `PIR_PHONE_SERVER_*` 变量。
- [`builtins.md`](builtins.md) —— `phone` builtin 及其 cargo feature。
- [`cli.md`](cli.md) —— `pir rpc`、`pir server`、`pir client`。