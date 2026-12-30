# 环境变量

## Agent 目录与 sessions

| 变量 | 含义 |
|---|---|
| `PIR_AGENT_DIR` / `PIR_CODING_AGENT_DIR` / `PI_CODING_AGENT_DIR` | Agent 目录覆盖，第一个非空值生效（默认 `~/.pi/agent`） |
| `PI_CODING_AGENT_SESSION_DIR` / `PIR_SESSION_DIR` | Session 存储位置，第一个非空值生效（`--session-dir` 和 settings 的 `sessionDir` 也参与） |
| `PI_EXPERIMENTAL=1` | 对应上游 `areExperimentalFeaturesEnabled`。仅接受精确的 `1`。在没有 agent-dir 覆盖且不存在 settings 文件的情况下，正是它让首次运行的设置对话框出现 |
| `PI_EXT_RELOAD=1` | 精确的 `1` 会禁用持久化的 extension 失败负缓存，强制每个宿主都进行一次真实加载。该缓存只适用于一次性无头宿主（`print`、`--mode json`）；交互式/TUI/RPC 宿主从不跳过任何路径，因此在 print 运行中复测已修复的 extension 时，这个开关才有意义 |
| `PI_SESSION_FILE` / `PI_SESSION_ID` | 由宿主导出到 `bash` 子进程环境和共享 shell 池；不作为配置读取 |
| `PIR_BIN` | 导出到每个 `bash` 子进程：运行中 `pir` 二进制的绝对路径，且该二进制所在目录会被加到子进程 `PATH` 前面（遵循 shell 方言，因此 POSIX shell 绝不会得到 `;`+`:` 的混合形式）。正因如此，命令才能直接调用 `pir grep\|sed …`。由 pir 设置，不作为用户配置读取 |
| `PIR_SESSION_FILE` | 崩溃日志器的尽力而为 session 文件提示（存在打开的 session 时由宿主设置；未设置或为空 = 无提示） |
| `PIR_DISABLE_SESSION_MMAP` | 测试/诊断逃生口：任何取值都会强制使用流式 session 加载器，而不用只读的 `memmap2` 映射（该映射是前后对比测量的参考加载器） |
| `PI_PACKAGE_DIR` | 为 prompt 的 `<docs>` 小节定位的 package 资源目录（上游 `getPackageDir`；用于 Nix/Guix store 路径）。已设置且非空时优先；未设置/为空时回退到运行中 `pir` 可执行文件所在目录（若其中含 `README.md` 文件或 `docs/` 目录；发行归档会附带 `pir`、`pir-phone-server`、`README.md`），对应上游编译后二进制的 `dirname(process.execPath)` 分支。两者都无法解析时 = 无 `<docs>` 小节 |

## 模型与 providers

| 变量 | 含义 |
|---|---|
| `PI_PROVIDER` / `PI_MODEL` / `PI_REASONING_LEVEL` | 默认 provider/模型/thinking 覆盖 |
| `PI_CACHE_RETENTION=long` | pi-messages 的默认 cache retention |
| `PI_HTTP_PROXY`, `HTTPS_PROXY`, `HTTP_PROXY` | 请求代理（在 settings 的 `httpProxy` 之后） |
| `NO_PROXY`, `no_proxy` | 绕过代理的主机，采用 `reqwest::NoProxy` 形式（逗号分隔的主机/域名/CIDR，或 `*`）。对所有 provider 请求生效；上面的代理设置仍决定代理本身 |
| `PI_OAUTH_CALLBACK_HOST` | OAuth 回环回调主机 |
| `PI_CATALOG_BASE_URL` / `PI_OFFLINE` / `PI_SKIP_VERSION_CHECK` | 远程 catalog 端点覆盖 / 禁用所有网络调用（catalog overlay、更新检查）/ 禁用启动时的更新检查 |
| `ANTHROPIC_BASE_URL` | anthropic provider 的 Claude Code 网关 URL（models.json 的 `baseUrl` 优先） |
| `ANTHROPIC_AUTH_TOKEN` / `ANTHROPIC_OAUTH_TOKEN` | anthropic 请求的 Bearer 凭证（`Authorization: Bearer`） |
| `ANTHROPIC_MODEL`, `ANTHROPIC_DEFAULT_OPUS_MODEL`, `ANTHROPIC_DEFAULT_SONNET_MODEL`, `ANTHROPIC_DEFAULT_HAIKU_MODEL` | Claude Code 模型 id；不在 models.json 中时会被合成进 anthropic provider |
| `CLAUDE_CODE_MAX_CONTEXT_TOKENS` / `CLAUDE_CODE_MAX_OUTPUT_TOKENS` | 由环境合成的模型的上下文窗口 / 最大输出（默认 200000 / 32000） |
| `KIMI_CODE_OAUTH_HOST` / `KIMI_OAUTH_HOST` | Kimi coding provider 的 OAuth 主机，第一个非空白值生效（默认 `https://auth.kimi.com`）；会去掉末尾斜杠。对应上游 `getOauthHost` |
| `RUST_LOG` | 标准 `tracing` 过滤器，在安装了 subscriber 时生效。未安装时，`debug`/`trace` 级别的过滤器仍会把仅日志类诊断路由到 stderr（效果同 `--verbose`）。另见 `PIR_VERBOSE` |

## 工具与执行

| 变量 | 含义 |
|---|---|
| `PIR_TOOL_EXECUTION` / `PIR_MAX_PARALLEL_TOOLS` / `PIR_FAIL_FAST` | 工具批次模式覆盖 / 并行批次上限 / 工具批次快速失败。仅当批次内所有工具都声明 `execution_mode: parallel` 时该批次才并行；`bash`/`powershell` 声明 `Sequential`（这是执行模式开关，而非已移除的副作用标志），因此 shell 调用逐条执行 |
| `PI_BASH_COMMAND` | 由 pir 设置，不作为用户配置读取。Windows 的 Git Bash 下解析出的 `ShellConfig` 用 `env` 命令传输：长命令追加到 argv 会撑爆 Win32 命令行，所以 shell 以 `-c` runner 启动，先 eval 这个变量再 unset，子进程因此永不继承该命令。其他 shell 直接把命令作为末尾的 `-c` 参数。该传输上的排队 job spec 不带 `command`，命令文本改由这个变量交接（见 [sessions-and-jobs.md](sessions-and-jobs.md)） |
| `PIR_MAX_TURNS` | print/RPC/server 的每 prompt 轮次上限（默认 1000；一个轮次 = 一次模型请求，而非一次 tool call）。只接受正整数；`0`/无效值保持默认。SDK 的 `AgentBuilder` 与原生 `CreateAgentSessionOptions` 都默认 1000；两者都不读此变量。TUI 忽略它，使用同样的 1000 轮上限 |
| `PIR_CODEMODE_WORKER=0` | 禁用 codemode worker 进程（改用线程回退） |
| `PI_CODEMODE_MAX_WORKERS` | 整个进程中所有 session 同时存活的最大 codemode worker 进程数（默认 `2`）。正整数覆盖；`0`、负数或无效值保持默认。每次准入时都会读取，因此宿主可在运行时提高。后续脚本会等待空闲 worker；当一个进程运行多个 session（例如进程内 subagent）时应提高该值 |
| `PIR_CODEMODE_TIMEOUT_MS` / `PIR_CODEMODE_MAX_OUTPUT_CHARS` / `PIR_CODEMODE_MAX_OUTPUT_ITEMS` | Codemode 沙箱限制 |
| `PIR_CODEMODE_MEMORY_MB` | Codemode 沙箱堆上限覆盖（`0` = 不设上限；默认 128） |
| `PIR_TOOL_MAX_SOURCE_BYTES` | `edit`、图像解码和 grep 上下文读取的整文件源代码上限（默认 67108864 = 64 MiB；`read` 为流式读取，不受此限）。正整数覆盖；`0`/格式错误时回退而非禁用该保护 |
| `PIR_READ_BEFORE_EDIT` | 对已存在文件的 `edit`/`write` 门控：`off`（不检查；默认，上游 pi 没有该门）、`warn`（继续但给出警告）、`edit-warn`（对部分/过期读取，edit 可继续但给出警告；write 保持严格）、`edit-partial`（部分、过期或从未读取时 edit 继续但给出警告；`write` 保持严格），或 `enforce`（拒绝任何不完整读取）。不区分大小写；`0`/`false`/`disabled` = `off`，`warning` = `warn`；未设置/无法识别 = balanced 和 efficient 下均为 `off`。部分读取仍须未被修改（mtime/size）；新文件写入绕过该检查；成功的写入/编辑会刷新台账；在 session 构建时解析一次 |
| `PIR_TOOL_OUTPUT_MAX_LINES` / `PIR_TOOL_OUTPUT_MAX_BYTES` | `read`/`bash` 输出截断上限。正整数覆盖；否则 `PIR_PERF_PROFILE=efficient` 使用 1,000 行 / 24 KiB，其他 profile 使用历史的 2,000 行 / 50 KiB。`read` 的继续提示脚注和 `bash` 的尾部脚注会报告生效的限制 |
| `PIR_NATIVE_FALLBACK=0` | 禁用 `pir grep\|sed` 回退到系统工具（`0`/`false`；未设置或任何其他值保持启用） |
| `PIR_CONTEXT_MODE_ROUTING` / `PIR_CONTEXT_MODE_INDEX_RESULTS` | `context-mode` 的 `tool_call` 路由 / `tool_result` 自动索引。两者默认开启；由 `0`、`false`、`off` 或 `no` 禁用（未设置或任何其他值保持开启） |
| `PI_EXT_MEMORY_MB` / `PI_EXT_STACK_MB` / `PI_EXT_GC_THRESHOLD_MB` / `PI_EXT_CALL_TIMEOUT_MS` / `PI_EXT_HOOK_TIMEOUT_MS` / `PI_EXT_BEFORE_AGENT_START_TIMEOUT_MS` | Extension 运行时 QuickJS 限制与生命周期预算（覆盖 `extensionLimits`；见 [extensions.md](extensions.md)） |
| `PIR_GC_PROFILE` | Extension 运行时的具名 GC 节奏 profile：`low` / `balanced`（4 MiB GC 阈值）/ `throughput`（16 MiB）。只设置基础默认值——settings 文件和 `PI_EXT_GC_THRESHOLD_MB` 会覆盖它。空值或未知值会被忽略并给出诊断，保持内置默认 |
| `PIR_EXT_JIT` | `1`/`on`/`true` 给 extension 运行时挂上分级 JIT 后端。只在 `js-jit` 构建里生效（发布的二进制不是这种构建）。默认关闭：一个真实插件（`pi-tool-repair`）在后端下运行略慢、体积多约 5 MB，而纯算术循环能到 1.2–2.4 倍。见 [extensions.md](extensions.md#jit-现状) |
| `PIR_EXT_BYTECODE` | `0`/`false`/`off` 强制每个 JS shim 走源代码路径，而不用预编译的 QuickJS bytecode blob。开发辅助：blob 的 guard 头部记录的是 payload 而非源码，因此编辑 shim 的 `.js.txt` 而不重新生成，否则会加载旧代码 |
| `PIR_EXT_BYTECODE_CACHE` | `0`/`false`/`off` 禁用磁盘 + 内存的 transpiled-module 缓存。默认开启：模块以 schema hash 为键，内存中上限 512 条 / 32 MiB，磁盘上 1024 个文件 / 64 MiB（淘汰至 768 条 / 48 MiB）。小于 1 KiB 的源码不进缓存：blob 约为源码 2 倍大，微模块重新编译比读回更便宜 |
| `PIR_EXT_WARM` | `0`/`false`/`off` 关闭安装期预热。默认开启：`pir install`/`pir update` 会把包内扩展模块及其相对导入预编译进字节码缓存，因此安装后的第一次会话不再付转译/编译成本（输出 `Warmed N extension module(s)`）。只编译不执行（`Module::declare` 不会运行插件代码），且永不让安装失败 |
| `PIR_EXT_SHIM_SRC` | 非空（且不为 `0`/`false`/`off`）时，从 checkout 的 `crates/pir-js-runtime/assets/js/*.js.txt` 读取每个 JS shim（包括 prelude 与拼接出的 globals bundle），而不用内嵌 blob。仅在编译时 checkout 路径仍存在时生效，因此安装后或移动过的二进制会静默继续使用 blob |
| `PIR_QJS_ALLOC` / `PIR_QJS_ALLOC_STATS` | `PIR_QJS_ALLOC=pool`（不区分大小写）让 extension 运行时选用 pool 分配器；包括未设置在内的其他所有值保持默认分配器。`PIR_QJS_ALLOC_STATS=1`（精确值）收集 pool 分配器统计；未选择 pool 时忽略 |
| `PIR_PACKAGE_COMMAND_TIMEOUT_MS` | 单个 package manager / git 子进程的截止时间（默认 300000 = 5 分钟）。正整数可覆盖，以便慢速网络也能完成；`0`/格式错误保持默认。注册表查询或克隆卡住时，绝不能永远阻塞启动或交互式的 `pir install` |
| `PIR_JS_MEMORY_MB` | `pir js` 运行的堆上限（MiB）。`0`/未设置 = 不设上限。格式错误的值（包括负数）会报告到 stderr 并被忽略。`pir js` 既不读 `PI_EXT_MEMORY_MB` 也不读 `extensionLimits` |
| `PIR_MIN_BASE_URL` / `PIR_MIN_API_KEY` / `PIR_MIN_MODEL` / `PIR_MIN_SYSTEM_PROMPT` / `PIR_MIN_CWD` | 仅用于零特性 `pir-minimal` 二进制的默认值，在对应的 CLI 标志缺省时各自生效：端点、凭证（回退到 `OPENAI_API_KEY`）、模型 id、system prompt 和工作目录（默认 = 进程 cwd）。空白值会被跳过。常规 `pir` 二进制忽略这五个变量 |
| `PIR_NODE_SHIM` | 在 node 可执行文件 shim 路由到 JS runner 的每个子进程上设置的标记。由 pir 设置，不作为用户配置读取 |

## Subagents

| 变量 | 含义 |
|---|---|
| `PIR_SUBAGENT_MAX_TURNS` | 每个子进程的轮次上限（一个轮次 = 一次模型请求；默认来自 `performance.subagentMaxTurns`：balanced 1000，efficient 100）。正整数覆盖 settings 值；`0` 移除上限；格式错误/负数值保持解析出的设置。每次 `subagent` 调用时解析，并应用于每个 single/chain/parallel 子进程 |
| `PIR_SUBAGENT_MAX_TOTAL_TOKENS` | 每个子进程的累计 token 预算（`input + output + cache_read + cache_write`）。默认来自 `performance.subagentMaxTotalTokens`：balanced 无限，efficient 100,000。正整数覆盖；`0` 禁用预算；格式错误/负数值保持解析出的设置 |
| `PIR_SUBAGENT_WALL_CLOCK_MS` | 每个子进程的墙钟预算（毫秒，默认 1800000 = 30 分钟）。正整数覆盖；`0` 禁用预算；格式错误/负数值保持默认。每次 `subagent` 调用时解析，并应用于每个 single/chain/parallel 子进程 |
| `PIR_SUBAGENT_DEPTH` / `PIR_SUBAGENT_API_KEY` | 父进程在 process 模式 subagent 子进程上设置的内部标记（depth 从 1 开始；key 通过环境传递而非 argv，因此不会出现在进程列表中）。由 pir 设置，不作为用户配置读取 |
| `PIR_SUBAGENT_REPORT` / `PIR_SUBAGENT_RUN_ID` | process 模式子进程上的内部标记：第一个启用子进程的 `send_to_parent` stderr 上报工具，第二个携带它在每条上报中打上的 run id。由父进程设置，不是用户配置 |

## Server / 远程

| 变量 | 含义 |
|---|---|
| `PIR_SERVER_ADDRESS`, `PIR_SERVER_AUTH_TOKEN` | 远程 server 绑定地址 / bearer token |
| `PIR_SERVER_ALLOWED_ROOTS` | Server 可访问的工作区根 |
| `PIR_SERVER_MAX_CONNECTIONS`, `PIR_SERVER_MAX_CONNECTION_BODY_BYTES`, `PIR_SERVER_MAX_REQUEST_BODY_BYTES` | Server 限制 |
| `PIR_SERVER_MAX_SESSIONS` / `PIR_SERVER_MAX_SUBSCRIPTIONS` | 活跃 session 上限（默认 256）/ 每连接的 `pir.session` 订阅数（默认 64）。接受 `1..=1000000`；格式错误/越界保持默认 |
| `PIR_SERVER_IDLE_TIMEOUT_SECS` | 握手后每次读取的空闲超时（秒），有活动时重置（默认 300）。接受 `1..=86400`；格式错误/越界保持默认 |
| `PIR_ALLOW_REMOTE_AGENT` / `PIR_ALLOW_REMOTE_BASH` | 远程能力门控，各自仅由精确的 `true` 或 `1` 启用。`PIR_ALLOW_REMOTE_BASH` 默认关闭；`PIR_ALLOW_REMOTE_AGENT` 默认**开启**（历史 `Server::bind` 行为）——设为 `false` 可拒绝来自远程客户端的 prompt。见 [remote.md](remote.md#安全模型) |

`pir server` 需要 `PIR_SERVER_AUTH_TOKEN`；`--allow-unauthenticated` 是显式的
本地开发选用开关（没有对应的环境变量写法）。回环地址
并非用户隔离：没有 token 时，任何本地进程都能使用 server 的
模型凭证和工作目录。Token 以常数时间比较，且从不记录日志。

## 运行时与线程

| 变量 | 含义 |
|---|---|
| `PIR_TOKIO_WORKERS` / `PIR_TOKIO_MAX_BLOCKING` | 主 tokio 运行时的工作线程数（未设置 = tokio 默认，每核一个；正数被限制在 `1..=64`；`0`/格式错误保持默认）/ 阻塞池上限（未设置 = 每核两个，限制在 `4..=32`；正数限制在 `1..=512`；`0`/格式错误保持自适应值） |
| `PIR_ENV_DAEMON_WORKERS` / `PIR_ENV_DAEMON_MAX_LONG_REQUESTS` | `pir env-daemon` 的文件操作工作线程数（未设置 = 检测到的并行度，限制在 `2..=8`；正数限制在 `1..=64`；`0`/格式错误保持自适应值）/ 每个 daemon 的并发 `exec`/`watch`/`pty` 请求数（默认 32；正数限制在 `1..=256`；`0`/格式错误保持 32；超过上限返回结构化的 `EAGAIN`） |
| `PIR_EXECUTABLE` | 覆盖本地 `env-daemon`、远程 daemon 上传和子 session 重入所用的 pir 镜像（未设置/为空 = 运行中的可执行文件） |
| `PI_ENV_DAEMON` | 任意版本的独立 `pi-env` daemon 二进制绝对路径（以 protocol 1 为契约），用于远程系统，替代分发 pir 自己的镜像。这让跨平台部署成为可能，否则 pir 会拒绝而非猜测一个它未构建的 daemon |
| `PI_ENV_SSH_HOST` | 非空时启用工具的远程 SSH 环境。这是工具层的唯一决策点：未设置/空值让所有工具走本地路径 |
| `PI_ENV_SSH_USER` / `PI_ENV_SSH_PORT` / `PI_ENV_SSH_KEY` / `PI_ENV_SSH_PROGRAM` | SSH 目标用户、端口、身份文件与程序 |
| `PI_ENV_SSH_KNOWN_HOSTS` | 主机密钥文件；默认 `<agent-dir>/mobile/known_hosts`，从不使用用户的 `~/.ssh/known_hosts` |
| `PI_ENV_SSH_ALIAS` | 连接别名；默认 `pi-env-<host>` |
| `PI_ENV_REMOTE_CWD` / `PI_ENV_REMOTE_SHELL_PATH` | **远程机器**上的工作目录与 shell；未设置时用 daemon 自己的 hello cwd/probe。本地设置 `shellPath` 有意不转发 |

## TUI 与杂项

| 变量 | 含义 |
|---|---|
| `PIR_TRUST_PROJECT=1` / `PIR_NO_CONTEXT_FILES` | 预先信任项目（跳过 trust 对话框）/ 跳过 AGENTS.md/CLAUDE.md 发现 |
| `PIR_DISABLE_TERMINAL_QUERY` / `PIR_TERMINAL_COLOR_SCHEME_NOTIFY` | 禁用 OSC 终端查询（program status / bg color）/ 写入 mode-2031 明暗通知序列（未设置时只记录状态而不写入；任何已设置的值，不解析，都会写入） |
| `PIR_TUI_VT_INPUT=0` / `=false` | 仅 Windows：选择不启用 `ENABLE_VIRTUAL_TERMINAL_INPUT`。默认为开（上游 `enableWindowsVTInput`；TUI 掌管控制台的 VT 字节流，使 bracketed-paste 标记能在 ConPTY 下存活）。未设置、`1` 及其他任何值保持默认；安装为尽力而为，拒绝该模式的控台会回退到 crossterm 的 `INPUT_RECORD` 解析器 |
| `PIR_TUI_TERMINAL_INPUT_BUDGET_MS` | 原生 `onTerminalInput` hooks 的延迟后备上限，单位 ms（默认 5000）。正整数，超过 60000 的值被截断；`0`、负值和非数字回退到 5000。内联的 5 ms 等待会被限制在这个总预算内 |
| `PIR_TUI_INPUT_TRACE` | 每秒向 `<agent dir>/pir.log` 输出一行 `tui-input-trace`（已排空事件、粘贴合并、已处理按键/粘贴、编辑器/布局/渲染计数器）。默认关闭；任何非空且不为 `0` 的值都会启用 |
| `PIR_TUI_SEARCH_TRACE` / `PIR_TUI_SEARCH_TRACE_FILE` | 任何已设置的值都会为 alt-screen 搜索/渲染管线的每个被测片段向 `PIR_TUI_SEARCH_TRACE_FILE` 追加一行制表符分隔的延迟记录（默认是进程工作目录下的 `pir-search-trace.log`）。默认关闭：sink 只解析一次，之后每个调用点只需一次 `OnceLock` 读取，关闭时还有一次分支判断。关闭时行为不变 |
| `PI_PROGRAM_STATUS=1` / `PI_HARDWARE_CURSOR` / `PI_CLEAR_ON_SHRINK` / `PI_TELEMETRY` / `PIR_VERBOSE` | 强制启用 OSC 7501 program status / 硬件光标渲染 / 主屏幕重绘的 `clearOnShrink` / 遥测模式覆盖 / 详细日志（这三个设置也有 `/settings` 行；`showHardwareCursor`、`terminal.showTerminalProgress` 和 `terminal.clearOnShrink` 实时生效，PIR-TUI-017/018） |
| `PI_CLIPBOARD_OSC52=1` | 在本地剪贴板写入后，同时通过 OSC 52 发送文本（如同经 SSH）。当远程客户端在没有 SSH 变量的情况下访问 TUI 时使用 |
| `PI_HYPERLINKS` | OSC 8 超链接覆盖：精确的 `1`/`0` 强制开/关；其他任何值（包括 `auto`）保持检测到的值。显式覆盖还会跳过原本在 tmux 下决定超链接的 tmux 探测 |
| `PI_TRUE_COLOR` | Truecolor 覆盖：精确的 `1`/`0` 强制开/关；其他任何值（包括 `auto`）保持检测到的值 |
| `PI_IMAGE_PROTOCOL` | 内联图像协议覆盖：`kitty`/`iterm2` 强制使用，`none`/`0` 禁用（不区分大小写）；其他任何值保持检测。它参与与 `terminal.images` 相同的能力解析，后者决定 settings 菜单中的图像行，并为 `/image` 选择协议输出或半块输出 |
| `PI_TUI_ESC_TIMEOUT` | 单独 ESC 之后等待多久才将其视为 Escape（毫秒）：正数替换默认值（小数部分截断）；SSH 下（`SSH_CONNECTION`/`SSH_TTY`）默认 `100`，其他情况 `10`。如果 Alt 键输入被误读为 Escape，可调高此值 |
| `PIR_IMAGE_MODEL` | `pir image generate`（以及 `sdk::generate`）使用的目录图片模型 `<provider>/<id>`，例如 `openai/gpt-image-1`。不设置时取第一个凭据可解析的内置默认（先 `openai`，再 `google`）；`--model` 优先于此变量。`pir image models` 可列出目录 |
| `VISUAL`, `EDITOR` | `externalEditor` 设置为空时的外部编辑器（Ctrl+G）：先 `VISUAL`，再 `EDITOR`；空白值跳过；Windows 默认 `notepad`，其他平台 `nano` |
| `PI_SHARE_VIEWER_URL` / `PI_RADIUS_GATEWAY` | `/share` gist 查看器 URL 前缀（默认 `https://pi.dev/session/`）/ Radius 网关覆盖（默认 `https://radius.pi.dev`） |
| `PIR_NATIVE_SHELL_URL` / `PIR_NATIVE_SHELL_MODEL` | `pir-native-shell` 无头桌面 harness 驱动的端点（`OpenAiCompletions`；默认 `http://localhost:11434/v1`）/ 发送给它的模型 id（默认 `default`）。只有 native-shell crate 读取它们；常规 TUI/CLI 从不读取 |

`RADIUS_API_KEY` 及其他 provider 密钥列在 `pir auth` 和
[`providers.md`](providers.md) 中。

## 加载与选择

| 变量 | 含义 |
|---|---|
| `PIR_PREFER_NATIVE=0` | 选择退出 native 优先：保留已安装/已选的 JS package 而非其完整原生移植（`subagent`、`mcp`、`codemode`、`tool-search`、`todo`、`context-mode`）。默认开启，因为原生移植的意义就在于让未修改的插件获得原生吞吐量。`tool-repair` 和 `phone` 的单面规则不受影响 |
| `PIR_SYSTEM_PROMPT_FILE` | 从该文件读取 system prompt，而非已发现的 `SYSTEM.md`。读取失败会中止 print 运行 |
| `PIR_TOOL_MAX_SOURCE_BYTES` | 必须物化整个文件的工具读取（`edit`、图像解码、grep 上下文）的上限；默认 64 MiB。格式错误或 `0` 会回退到默认值而非禁用该保护 |

## Builtins

| 变量 | 含义 |
|---|---|
| `PIR_CONTEXT_MODE_MEMORY_MB` | `context-mode` 的 QuickJS 堆上限（MiB，默认值及最大值 512；`0` = 不设上限） |
| `PIR_FOREMAN_PIR` | 覆盖 process-router subagent 和独立 foreman 运行所启动的 `pir` 二进制（未设置 = 当前可执行文件） |
| `PIR_FOREMAN_STRICT_EXIT` | "未经校验的运行不算成功"的独立作业形式：从未写入 journal 或未达到 `VERIFIED` 的运行会以非零码退出（见 [`foreman.md`](foreman.md)） |
| `PIR_START_PLAN` | `--plan` 简写把它设为 `1`，让 mode host 在首个会话绑定时进入 plan 模式。process 模式的 worker 会剥离该变量；它不是用户配置 |
| `PI_PHONE_CUSTOM_EVENTS` | 逗号分隔的额外命名空间事件列表，phone relay 会将其转发给设备。由无引擎依赖的 `pir-builtin-phone` crate 解析，因此 relay 与客户端不会对被接受的名称产生分歧；空/未设置时不转发任何事件 |
| `PI_PHONE_SESSION_POOL_EXECUTABLE` | Phone session pool 启动其子 session 所用的可执行文件（未设置/空白 = 运行中的二进制）。让所有者可以传入自己的镜像，而不必改动进程中所有其他 session 共享的进程级环境 |
| `PI_PHONE_SERVER_URL` / `PI_PHONE_DEVICE_TOKEN` / `PI_PHONE_TOKEN` / `PI_PHONE_DEVICE_NAME` / `PI_PHONE_DEVICE_ID` | 命令行省略时 `/phone-start` 的默认值：server URL、device token（`PI_PHONE_DEVICE_TOKEN` 优先于 `PI_PHONE_TOKEN`）、device name 和 device id。显式参数与 flag 会覆盖它们；持久化的 `<agent dir>/phone-device.json` 只在没有提供 device id/name 时补这两个值，永远不会补 URL 或 token。缺少 URL 或 token 是错误，而非静默无操作 |
| `PI_TOOL_REPAIR_DEBUG` | 任何非空值都会打开 `tool-repair` builtin 的调试诊断（上游 `src/index.ts:25`）。空或未设置保持关闭 |
| `PI_PHONE_CHILD` | Phone session pool 在它启动的每个子进程上设置的标记，使空闲消息路径能区分池化子进程与父 session。由 pir 设置，不作为用户配置读取 |
| `PI_SUBAGENTS_PI_CODING_AGENT_PACKAGE_ROOT` | `pi-subagents` extension 在无法从 `process.argv[1]` 或 `import.meta.resolve` 找到宿主 pi package 时查询的环境变量覆盖。pir 导出自己的物化根目录（`<agent dir>/pir/host-pi-package`），使独立 runner 能加载 SDK 入口；可将其设为指向不同的宿主 package |

### Phone server（`pir-phone-server`）

| 变量 | 含义 |
|---|---|
| `PIR_PHONE_SERVER_PEPPER` | 用于哈希 device token 的 server 密钥。必须至少 32 个字符。回退到 `<data-dir>/secret`，由 `pir-phone-server init --data-dir …` 写入；两者都不存在时 server 拒绝启动 |
| `PIR_PHONE_SERVER_METRICS_TOKEN` | 指标端点的 Bearer token。空/未设置会禁用需认证的指标访问 |
| `PIR_PHONE_SERVER_MAX_RESIDENT_SESSIONS` | 同时驻留内存的 session 数上限（默认 `100000`）。正整数覆盖；格式错误保持默认 |
| `PIR_PHONE_SERVER_MAX_OUTBOUND_QUEUE_BYTES` | 每客户端出站队列上限（默认 `16777216` = 16 MiB） |
| `PIR_PHONE_SERVER_MAX_PENDING_COMMANDS` | 等待 agent 回复的命令上限（默认 `100000`） |
| `PIR_PHONE_SERVER_MAX_TRANSCRIPT_REQUESTS` | 每用户并发 transcript 请求上限（默认 `2`，最小 `1`） |
| `PIR_PHONE_VAPID_PRIVATE_KEY` | 可选的 Web Push VAPID P-256 私钥（base64url 标量）。未设置时 relay 首次启动生成并写入 `<data-dir>/vapid.json` |
| `PIR_PHONE_VAPID_SUBJECT` | 可选的 VAPID `sub` 声明（`mailto:` 地址或 URL），默认 `mailto:admin@localhost` |

## 诊断（内部）

仅供开发者的开关：它们改变日志或测试接缝，不属于用户可以依赖的行为。

| 变量 | 含义 |
|---|---|
| `PIR_MCP_DEBUG` | 为被阻塞的 MCP dispatch 打印 dispatch 截止时间诊断 |
| `PIR_PERF_TRACE` | session 构建前后的性能追踪 |
| `PIR_DEBUG_RPC` | run-claim 时的 `[rpc-debug]` stderr 行 |
| `PIR_PAGED_DEBUG` | 用于 compaction 窗口计算的 `DBG paged threshold` 行 |
| `PIR_ALLOC_TRACE` | TUI 分配器追踪（堆 profile 测试） |
| `PIR_EXT_SKIP_PRELUDE` / `PIR_EXT_SKIP_NODE_BUILTINS` | Extension 启动时跳过 JS host prelude / node builtin 引导（测试接缝；会破坏依赖它们的 extension） |
| `PIR_RESUME_ON_ERROR=1` | 恢复时，若叶子是一次失败请求，则注入合成的续接 prompt（默认关闭） |
| `PIR_FAIL_FAST` | 在测试/批处理上下文中遇到第一个错误即快速失败 |
| `PIR_ALLOC_TRACE_FILE` | TUI 分配器追踪样本行的目标（每次运行一个 JSON 对象）。默认是系统临时目录下的 `pir-alloc-trace-<pid>.jsonl`。尽力而为：缺失或不可写的路径绝不能干扰 TUI |
| `PI_TIMING` / `PI_STARTUP_BENCHMARK` | 启动阶段计时。`PI_TIMING`（严格 `1`）开启埋点；`PI_STARTUP_BENCHMARK`（`1`/`true`/`yes`）额外启用基准测试，且在非交互模式下会以 `PI_STARTUP_BENCHMARK only supports interactive mode` 报错。pir 在 `main_cli` 中对共享启动路径埋点，并把相同形状的报告打印到 stderr |

## 测试运行器逃生口

那些性质本身就是进程环境的测试套件（变量优先级、默认构建的 session 跟随 env、
子进程继承 env、以 `HOME` 为锚的 skill 扫描、崩溃钩子的 live-dir 读取）会固定该变量，
而非传入目录。进程级固定只有在单个测试独占进程时才无竞态，因此这些测试会调用
`tests/common/mod.rs::skip_without_nextest`，并打印 `SKIP` 行，除非它们
运行在 `cargo nextest` 下（每个测试一个进程——即 CI runner；用
`scripts/which_harness.sh` 查某个文件属于哪个 merged harness）。每个变量族都有自己的
单进程运行选项，供知道自己在做什么的场景使用：

| 变量 | 含义 |
|---|---|
| `NEXTEST_RUN_ID` | 由 nextest 自身设置；守卫检查的正是它的存在 |
| `PIR_ALLOW_SHARED_PROCESS_AGENT_DIR=1` | 允许在共享进程中运行固定 `PIR_AGENT_DIR` 的测试（只运行该测试，`--test-threads=1`） |
| `PIR_ALLOW_SHARED_PROCESS_HOME=1` | 对固定 `HOME` 的测试同上 |
| `PIR_ALLOW_SHARED_PROCESS_TEMP=1` | 对固定 `TMP`/`TEMP`/`TMPDIR` 的测试同上 |
| `PIR_ALLOW_SHARED_PROCESS_PACKAGE_DIR=1` | 对固定 `PI_PACKAGE_DIR` 的测试同上 |
| `PIR_TEST_PROVIDER_STREAM_EVENT_TIMEOUT_MS` | provider 流式 SSE 事件流的单流超时预算。knowledge/emulator 测试会设一个很短的预算（`150`），让卡住的流快速失败而不是耗尽生产预算；不设置则保持生产值 |

在同一进程运行其他套件时设置其中任何一个，都会重新引入
`.audit/review-2026-11-23/findings.jsonl` 中记录为 TEST-2 的竞态。
