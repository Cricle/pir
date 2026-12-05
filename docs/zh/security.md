# 安全边界

信任与认证模型，集中在一处。默认值保守；每个逃生口都已命名，且除非你打开，
否则关闭。

## 远程服务器（`pir server`）

`pir server` 需要 `PIR_SERVER_AUTH_TOKEN`。该 token：

- 以**恒定时间**比较，
- **绝不记录日志**，
- 在握手完成**之前**检查。

它提供认证，**不提供传输加密**。保持
`PIR_SERVER_ADDRESS` 在回环或私有网络上，或把它置于
经过认证的 TLS 代理或 VPN 之后。

### `--allow-unauthenticated` 仅用于本地开发

没有 token 时，**任何本地进程**都能创建 session、使用服务器的
模型凭据，并在其工作目录下读写文件。回环绑定
**不会**隔离其他本地用户。绝不要在共享
主机上使用该参数：它要求 `PIR_SERVER_AUTH_TOKEN` 未设置，因此设置该 token
就是重新关闭它的方式。

### 限制

| 变量 | 用途 |
|---|---|
| `PIR_SERVER_ALLOWED_ROOTS` | 服务器可以触及的工作区根 |
| `PIR_SERVER_MAX_CONNECTIONS` | 并发连接数 |
| `PIR_SERVER_MAX_CONNECTION_BODY_BYTES` / `PIR_SERVER_MAX_REQUEST_BODY_BYTES` | 请求体上限 |
| `PIR_SERVER_MAX_SESSIONS` | 活跃 session 上限（默认 256） |
| `PIR_SERVER_MAX_SUBSCRIPTIONS` | 每个连接的 `pir.session` 订阅数（默认 64） |
| `PIR_SERVER_IDLE_TIMEOUT_SECS` | 握手后每次读取的空闲超时（默认 300） |

越界或格式错误的值会保留默认，而非 fail-open。

### 远程执行闸门

| 变量 | 默认 | 作用 |
|---|---|---|
| `PIR_ALLOW_REMOTE_AGENT` | **开启** | 控制远程客户端是否可发送 prompt。默认开启以保留历史上的 `Server::bind` 行为；设为 `false` 或 `0` 以拒绝来自远程客户端的 prompt 执行 |
| `PIR_ALLOW_REMOTE_BASH` | 关闭 | 关闭时，bash 工具会被**从每个 session 的注册表中排除**，因此远程 prompt 即使模型要求也绝不可能运行 shell 命令 |
| `PIR_ALLOW_PARALLEL_SIDE_EFFECTS` | 关闭 | 控制并行的具有副作用的工具调用 |

`PIR_ALLOW_REMOTE_AGENT` 和 `PIR_ALLOW_REMOTE_BASH` 恰好接受 `true` 或 `1`
以启用；`PIR_ALLOW_PARALLEL_SIDE_EFFECTS` 同样恰好接受 `true` 或 `1`。
其他任何值（包括 `yes`、`on`、`2`）都会让该值保持关闭——除了
`PIR_ALLOW_REMOTE_AGENT` 未设置时的默认是开启，所以那里的拼写错误会*禁用*
执行，而非启用它。认证是一个独立的轴：无法执行该 agent 的
已认证客户端仍然可以读写 session 状态。

## 项目信任

项目作用域资源——`.pi/extensions`、`.pi/skills`、项目 settings——
受**信任闸门**控制。满足以下任一条件时，项目即被信任：

1. 命令行上的 `--approve` / `-a`，
2. 环境中的 `PIR_TRUST_PROJECT=1`，
3. `<agentDir>/trust.json` 中记录的决定。

`--no-approve`（`-na`）为一次运行强制走不受信任路径。settings 中的
`defaultProjectTrust` 为没有记录决定的项目设置默认值。不受信任的
项目跳过项目作用域发现；用户作用域资源绝不受闸门控制。

`AGENTS.md` / `CLAUDE.md` 的加载是独立的：它由
`--no-context-files` 控制，而非信任。

## 文件系统约束

- `read`、`write` 和 `edit` 会针对打开的句柄重新建立约束，以便
  在检查与使用之间发生的重命名无法逃出工作区。
- Spill 文件以 `create_new` 创建（绝不跟随符号链接，也绝不
  覆盖共享临时目录中预先放置的文件），在 Unix 上模式为 `0600`，
  并且会被清扫。在 Windows 上模式标志不适用，因此 spill
  文件的私密性仅取决于它落入的临时目录。
- 对已通告的 spill 路径（`Full output:
  <path>`）的工作区外豁免绑定到文件在创建时的 OS **身份**，而非其名称：
  在已注册的 spill 路径上重新创建文件不会继承该豁免。
  在 Unix 上身份是 `(dev, ino)`，在 Windows 上是 128 位的 `FILE_ID_INFO` id——
  后者是因为 `Metadata::created()` 和较早的 64 位文件索引
  在 NTFS 上删除后重建时被测量为完全相同。当无法读取任何身份时，
  该路径会被拒绝。
- 远程 `write`/`edit` 是原子的。
- 环外 bash 命令会武装 `ShellTreeKill`，因此被杀死的命令无法
  留下孤立的子进程。
- `tools.commandTimeoutMs`（默认 120 秒）会在超时时杀死进程树。
  设为 `0` 可恢复上游的无默认超时行为——显式的
  按调用超时仍然优先。

## 凭据

存储在 `~/.pi/agent/auth.json`。在 Unix 上，文件创建为 `0o600`，其
目录为 `0o700`；**Windows 不施加等效的 ACL**，因此在那里文件
继承普通的按用户 profile 权限（`%USERPROFILE%` 默认按用户可读，但该文件
并未被显式限制）。
优先级：存储的 OAuth > 存储的 API key > 环境变量。Token 绝不
写入 session transcript，也绝不记录日志；`pir auth print-api-key` 是
唯一打印它的命令。

## Subagent 与进程执行器

`router=process` 将每个任务作为 `pir` 子进程运行。父进程的
provider 作用域凭据通过 `PIR_SUBAGENT_API_KEY` 传递——一个
环境变量，绝非 argv 中的密钥，因此它不会出现在进程
列表中。`PIR_SUBAGENT_DEPTH` 携带嵌套深度，使全局上限在
跨进程边界时保持有效。

## 扩展限制

JS 扩展的资源限制来自**全局** `extensionLimits` 加上
`PI_EXT_*`；项目 settings 无法放宽它们。扩展代码在普通 `--help` 期间绝不运行——
只有 `--help-extensions` 会加载它。

## 遥测

`enableAnalytics` 是**选择加入**的（默认 `false`）。
`enableInstallTelemetry` **默认开启**，会在检测到 changelog 更新后发送一次匿名的版本与
更新 ping；设为 `false` 可禁用。
两者都不发送 prompt、transcript 或文件内容。
