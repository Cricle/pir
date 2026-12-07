# FEATURES.md — feature 契约

这是契约，不是测量日志。当前基线：[`RESULTS.md`](../../../../RESULTS.md)。

> **Crate 归属（2026-11-21）：** 本文档中的引擎 feature 声明在
> `crates/pir-core/Cargo.toml` 中；`tui`/`image-protocol` 是由 `crates/pir-tui` 和 `pir-sdk` 拥有的
> 前端 feature。facade 原样转发每个面向用户的名称（`session`、`extensions`，……），
> 因此矩阵和所有有文档记载的命令都按描述工作。见
> [`architecture.md`](../../architecture.md)。
>
> **Builtin feature 转发到已发布的 crate（2026-11-25）：** 每个 builtin
> feature（`extensions` 下的 `subagent`、`mode`、`mcp`、`codemode`，
> `context-mode`、`tool-search`、`tool-repair`、`todo`、`memory`、`phone`）还会
> 启用匹配的可选 `pir-builtin-*` 依赖，该依赖携带该 builtin 的纯逻辑。
> 关闭某个 feature 会同时丢弃该 crate 和引擎内运行时，因此下文“feature 关闭”的行为不变。
>
> `mode` 是 `subagent` 的别名：foreman/plan session 模式只有
> 在它们委派所经由的 `subagent` 工具之上才有意义，因此启用
> `mode` 会启用 `subagent`。别名存在是为了让每个 builtin 都有以其自身名称命名的 feature，
> 而不是只能作为副作用触达。

## 1. 契约

1. agent loop + 直接管线是始终编译的核心，外加 `pir::minimal` profile，使
   `--no-default-features` 可运行；其他所有表面都是 cargo feature。`default = ["full"]`。
2. 关闭 feature 的构建必须可用：命令不存在或返回精确的有文档记载的 off-error（命令为 ``this build was built without the `X` feature``，`--tools` 诊断为 ``this build was compiled without the `X` feature``）。不 panic，不静默空操作。`pir grep|sed` 的原生回退是唯一的
   刻意静默互换（`--no-fallback`/`PIR_NATIVE_FALLBACK=0` 可禁用它）。
3. `#[cfg]` 绝不能改变 feature 开启的路径。
4. `Cargo.toml` 是单写入者：在设闸代码之前声明 feature/可选依赖。
5. `scripts/feature_matrix.sh` 断言 **125 次 cargo 调用**：89 个根包行（61 lib + 18 bin + 2 SDK consumer + 8 smoke）加上 36 个支持 crate 行（18 个抽取 crate × no-default + all-features）。除 `default`/`full` 外，每个可选 feature 都有自己的 `cargo check --lib --no-default-features --features <f>` 行。


## 2. Feature 图

**Core（始终编译）：** `agent`、`agent_session`、`ai`（纯 `/chat/completions` 适配器；
Responses/Codex/`pi-messages` 由 `provider-*` 设闸）、`minimal`（零 feature profile）、`config`、`compaction`、
`diagnostics`、`env_client`、`logging`、`plugins` 框架、`session_manager`、
`system_prompt`、`coding_agent::json` 和工具管线。`durable`、`telemetry`、`protocol`、AI 值类型
（`ai::types`/`ai::util`/`ai::event_stream`/`ai::error`/传输接缝）、终端文本助手（`text`）和
磁盘 session 记录类型（`session_manager::types`）是独立的 crate（`pir-durable`、`pir-telemetry`、
`pir-protocol`、`pir-ai-types`），在其历史路径重新导出；其中 `durable` 同时也是一个 cargo
feature。每个 core-tool 叶子都关闭（
七个 `tool-*` 叶子和 `grep-find`），因此 `register_core_tools` 是空操作，`CORE_TOOL_NAMES` 为空。
核心的 HTTP 栈（`ai::transport`/`ai::auth::http` 背后的 `reqwest` + native-tls）被刻意设为
无条件：纯 OpenAI 兼容适配器是核心（`minimal` profile 需要一个可运行的 wire
provider），且每个 OAuth 流都驱动共享的 auth HTTP 客户端，因此每个 feature 集——包括
`default-features = false` 的 SDK 嵌入——都继承它（PIR-SDK-029；docs/sdk.md 的 §Feature flags 有记载）。

| Feature | 设闸内容 |
|---|---|
| `default` | `full`（发布的默认）；其闭包触达每个可选 feature，因此默认与 `--all-features` 覆盖全部 |
| `provider-openai` | OpenAI Responses/Codex/`pi-messages` 适配器 + catalog 自动构造 |
| `minimal` | Profile 标记；不启用任何东西（`pir::minimal`/`pir-minimal` 是核心）；属于 `full`（空操作） |
| `provider-anthropic` | Anthropic messages |
| `provider-google` | Google/Vertex + service-account JWT |
| `provider-bedrock` | Bedrock + SigV4 |
| `provider-mistral` | Mistral conversations |
| `catalog` | 嵌入的 provider catalog：`CATALOG_FILES`/`embedded_catalog` 背后的 44 个 JSON 资源（852 KB）；由 `sdk` 隐含，属于 `full`；关闭时：builtin 注册表不贡献任何 provider，因此嵌入方必须自带 `models.json`（−0.81 MiB，`pir-minimal` 的 profile） |
| `cli` | clap argv；**bin 最小**；隐含 `print`/`rpc`/`export-html`；不隐含 `tools` |
| `print` | `pir print` 宿主（关闭时模块不存在；`cli` 总是隐含它） |
| `rpc` | JSON-lines RPC 宿主（关闭时模块不存在；`cli` 总是隐含它） |
| `export-html` | HTML session 导出；`cli` 和 `tui` 隐含它；无 `export-html` 的 `rpc` 构建会返回 off-error |
| `tool-read` | `read`（共享的约束/path 助手随它一起编译） |
| `tool-bash` | `bash` 工具（`BashTool`）；bash 模块/shell 池保持为核心 |
| `tool-powershell` | `powershell`（复用核心的 bash spawn/capture 机制） |
| `tool-edit` | `edit`；在 `tui` 下 TUI 编辑预览也会编译该模块 |
| `tool-write` | `write` |
| `tool-ls` | `ls` |
| `tool-background` | `bg_status` + `bg_abort` |
| `tools` | 覆盖上述七个 `tool-*` 叶子的元 feature |
| `grep-find` | 进程内 ripgrep `grep`/`find`；一个**独立叶子**——不隐含 `tools` 或任何 `tool-*`，因此仅搜索的嵌入方可以在没有 read/bash/edit/write/ls/background 的情况下编译 grep/find；`tool-grep`/`tool-find` 延后 |
| `image-tools` | `read` 中的内联图像（`image` crate；没有单独的 `image` 工具） |
| `image-resize` | 引擎侧图像编解码/缩放助手，而不启用完整的 `image-tools` 工具表面 |
| `tui` | 终端 UI：循环、编辑器、渲染器、剪贴板、主题、mermaid |
| `pir-native-shell/desktop` | 仅工作区的实验性 Native Shell/NSH + GPUI 桌面前端；用 `cargo build -p pir-native-shell --features desktop` 构建，不通过 `pir-sdk` |
| `pir-native-shell/mobile` | 仅工作区、按目标设闸的 iOS UIKit / Android JNI 适配器边界；不是已发布的 `pir-sdk` facade feature |
| `image-protocol` | TUI 中的半块预览渲染器（`/image`）**加上 `image` 编解码器**：预览和剪贴板 PNG 路径（粘贴的 JPEG/GIF/WebP 会被重新编码为 PNG）。在 `full` 中默认开启，可独立禁用；关闭时：`terminal.showImages: true` 渲染 `[Image: …]` 文本回退，且粘贴的、非 PNG 的图像会被丢弃（−1.1 MiB） |
| `extensions` | QuickJS、JS/TS + SWC、`node:*`、`codemode`、hooks/widgets |
| `context-mode` | `ctx_*` Code Mode（嵌入式 QuickJS 套件上的 JavaScript/TypeScript）+ FTS5/BM25（隐含 `extensions`） |
| `mcp` / `mcp-sd` | MCP 客户端 + builtin（隐含 `extensions`）/ `pir mcp-sd` stdio 服务器（隐含 `mcp`） |
| `env` / `env-daemon` | env-daemon 监视/列表后端（`notify` + `ignore`；单独存在时仅依赖，由 `env-daemon` 隐含）/ 内置 pi-env protocol-v1 daemon（`pir env-daemon`；隐含 `env`，`frame`/`decode` 保持为核心） |
| `server` | 树内 `pir server` |
| `client` | 远程客户端（`pir::client`、`pir client`） |
| `session` | JSONL 持久化、tail-page 读取器（引入可选的 `memmap2`）、发现 |
| `skills` | skill 发现/加载 |
| `jobs` | `pir jobs`（start/list/status/wait/log/reap/kill/clean）+ 脱离式 `__jobs-supervise` supervisor；由 `cli` 和 `subagent` 隐含。session 锁所需的共享 start-token 探测**不**设闸（它位于 `pir_core::process_probe`） |
| `checkpoint-cli` | 仅 `pir checkpoint` 的 argv 表面（list/restore/run）；由 `cli` 隐含。`edit`/`write` 通过其做快照的 checkpoint 引擎保持始终编译，因此 undo 行为绝不会分叉 |
| `sdk` | `pir::sdk` facade |
| `subagent` | 原生 `subagent` builtin + `/subagents` 活动 overlay（`ctrl+shift+a`）；配套 `mode` builtin 增加用户触发的 `/mode foreman` / `/mode plan` / `/mode normal`、持久化 foreman journal、`/approvals`（worker + plan 审批）、plan 提交/审批与执行移交、可选的 git-worktree 隔离、按任务的进程路由，以及 `pir foreman run/status/logs/abort/approve/deny/resume/clean` 脱离式运行 |
| `tool-repair` | tool-repair 流水线 |
| `tool-search` | BM25 `tool_search` |
| `todo` | `todo` builtin + `/todos`（UI session 中的交互式 overlay） |
| `memory` | 嵌入式 cm-memory 引擎：`memory` 工具、`/memory`、输入自动回忆 |
| `phone` | phone UI；会编译，默认**关闭** |
| `brush` | `pir __brush` 背后的嵌入式 bash |
| `full` | 上述全部（默认构建） |

中央 pi-phone 中继是一个独立的工作区包，**不是** `pir-sdk` 的
feature：用 `cargo build -p pir-phone-server` 构建它。`phone`
feature 只编译远程 agent 客户端（`/phone-start wss://...`）；
旧的嵌入式 HTTP 服务器已移除。见
[`docs/phone-server.md`](phone-server.md)。

**不是 feature 的：** `compaction` 是核心（公共类型横跨 21 个文件；拒绝 no-op 桩）；`durable` 是
默认开启的 `durable` feature，拉入独立的 `pir-durable` crate（在 `crate::durable` 重新导出；精简的
嵌入方用 `--no-default-features` 丢弃它）；`telemetry` 同样是独立 `pir-telemetry` crate 无条件重新导出的
（`Telemetry::noop()` 是关闭路径，不是 feature）；`bug_report` 由 `tui` 设闸；`print`/`rpc`/`export-html` 和 `env-daemon` 拆分是 feature。
剩余延后的拆分：`tool-grep`/`tool-find`（两者留在 `grep-find` 下）；`grep-find` 只拥有
`grep-searcher`/`grep-regex`/`ignore`，且不隐含任何 `tools`/`tool-*`。没有 `sqlite` feature：
`node:sqlite`/better-sqlite3 依托 `extensions`；`context-mode` 通过其
`extensions` 依赖经由 `rusqlite` 拉入捆绑的 SQLite。SDK 范围：[`docs/sdk.md`](../../sdk.md)。

## 3. 默认开启策略

默认开启：`subagent`、`mode`、`todo`。其他每个会编译的 builtin——`mcp`、
`codemode`、`context-mode`、`tool-search`、`tool-repair`、`memory`、`phone`——
默认**关闭**，仅在有东西指名它时加载：`-e
builtin:<name>`、`settings.extensions`（`+builtin:<name>` 会重新启用某个被更低
作用域禁用的 builtin），或 `--tools` / `defaultTools` 中指名该 builtin 所注册工具的条目。

这个理由来自测量，而非风格。之前的默认开启集合每次请求在 `tools[]` schema 中声明 25
个工具、共 **39,530 字节**，而上游是 4 个工具 / 2,527 字节，且该负载的 48% 是十二个 `ctx_*` 工具。
在六次测量过的读改 bug 猎捕中，`ctx_*` 被调用
**零**次——模型改用 `read`/`bash`/`grep`。每次请求支付约 15 倍的
schema 去暴露模型拒绝使用的工具，正是这个默认值要避免的。`phone` 已经是关闭的，出于其自身原因（它打开一条
到中央中继的出站连接，且需要服务器 URL/设备 token）。

`--tools codemode` 选择会自动把 `builtin:codemode` 带入计划
（`tool_selection::builtin_paths_for_selected_tools`），因此指名一个
默认关闭的工具仍然有效，无需额外的 `-e`。`--only-builtin` 只加载
Rust 内置（不扫描 settings/包，不加载 QuickJS、SWC 或 `node:*`）；
若两者同给，`--no-extensions` 胜出。

### 3.1 默认工具装配

**`balanced`（默认）声明上游 pi `DEFAULT_TOOL_NAMES` 的一个小超集。**
在没有 `--tools` / `settings.defaultTools` 时，完整
构建声明 **12 个工具**：注册激活的 core 九个加上三个
默认激活的 builtin-extension 工具。

Core 九个：`bg_abort`、`bg_status`、`bash`、`edit`、`find`、
`grep`、`ls`、`read`、`write`（`powershell` 保持已注册但未激活，
与上游完全一致）。Builtin 三个：`todo`、`subagent`、`submit_plan`——
即默认开启集合（§3）。`--no-extensions` 留下 core 九个；`codemode`、
`tool_search`、`powershell`、MCP 桥和十二个 `ctx_*` 工具保持
已注册但未声明，除非被选中或其 builtin 被启用。
上游 pi 声明四个（`read`、`bash`、`edit`、`write`），而此构建
把这些相同的四个列在**最前**（`DEFAULT_TOOL_NAMES` 顺序），然后其余
按字母顺序。

额外五个 core 是 pir 自身的能力——进程内 ripgrep
`grep`/`find` 对、`ls`，以及调度器拥有的 `bg_status`/`bg_abort`
控制（有关后台/脱离表面，见 `docs/tui.md` 和 `MAPPING.md`）。此前取代这一变更的
24 工具默认值每次请求测量约 33 KB 的
`tools[]` JSON，而上游的 4 工具为 2,527 B；这个 12 工具集合
因整个默认关闭的 builtin 层而更小（仅 `ctx_*` schema 就约 19 KB），
且此处不重新记录精确字节数——用
请求捕获来测量它，而不是相信一个过时的数字。

> `python` builtin 在该测量之后被移除（见 §5）。
> `~33 KB` 数字作为记录在案的历史基线保留，不再重新测量。

两种方式都能到达上游的四个，且都是一流的：

- `--tools read,bash,edit,write`（或 `settings.defaultTools`）——一个显式
  选择，与上游的集合相同；
- `--perf-profile efficient` / `PIR_PERF_PROFILE=efficient`——选择加入的
  profile，其隐式选择就是上游的 core 四个
  （[`docs/performance-profiles.md`](performance-profiles.md)）。

两者都让其他所有工具可触达：注册表从不会被
选择所过滤（F12），因此一个被排除但已注册的工具仍可通过
`--tools`、`tool_search`、MCP codemode 和嵌套调用调用。

## 4. 精简 profile

二进制 profile（`no-js`、`tui-slim`）需要 `cli`；`sdk-headless` 仅库；`minimal` 是
**零 feature** 的可执行 profile。大小与 opt-level 权衡：[`RESULTS.md`](../../../../RESULTS.md) 和
[`docs/sdk.md`](../../sdk.md) 的 §Packaging and size（较旧的 `logs/w18-help/q55/SIZE-TUNE-REPORT.md` 已不在
树中）。

| Profile | Feature 集 |
|---|---|
| `full` | `default = ["full"]` |
| `minimal` | `--no-default-features`（`minimal` 标记不增加任何东西）。构建 `pir-minimal`，而非完整的 `pir` CLI：一个 OpenAI 兼容 provider、一个 `read_file` 工具、内存 session |
| `no-js` | `cli,tui,env,env-daemon,server,client,subagent,tool-repair,tool-search,todo,memory,context-mode,phone,provider-*,tools,grep-find,image-tools,session,skills` |
| `tui-slim` | `cli,tui,tools,provider-openai,provider-anthropic,session,skills`（无 `env-daemon`） |
| `sdk-headless` | 裸 + 所需的 `provider-*`/`sdk` |

`tui-slim` 省略 `env-daemon`（其 `pir env-daemon` 返回 off-error；`no-js` 保留它）。Minimal 是
`/chat/completions` + `read_file` 仅此（限定在 cwd 内），无持久化/compaction/skills/MCP/extensions；
`memmap2` 仅用于 `session`。

### 4.1 SDK 可选性/最小性矩阵（已测量，v7）

每个 SDK feature 的嵌入大小/运行时成本权威。方法与完整
数据：外部消费者 `.play/lanes/lane-sdk-dev/apps/quickstart-copy/README.md`
（证据 `.play/evidence/lane-sdk-dev/round28-sdk-matrix/` +
`round29-engine-driven/`，2026-11-11）。一个消费者二进制
（`default-features = false, features = ["sdk"]`，每行一个 feature），release
GNU，fat tables 按组合固定。

| 在 `sdk` 之上的 Feature | 二进制 Δ | 新增包（cargo tree） | 运行成本（堆存活 / WorkingSet） |
|---|---:|---|---|
| （仅 sdk 基线） | 38,072,320 B / 339 pkgs | reqwest+hyper+native-tls（有文档的核心栈，PIR-SDK-029） | R28 100 条脚本化 prompt：6.25 / 16.8 MiB；R29 engine-probe 基线：2.18 / 15.5 MiB |
| `session` | +0.22 MiB | memmap2（+1） | 常驻 tail + 投影 |
| `tools` | +1.82 MiB | +0 | 首个 prompt 时堆 +178 KiB（较基线 182,423 B） |
| `todo` / `subagent` / `tool-repair` / `tool-search` / `skills` | +0.07–0.70 MiB | 各 +0 | 各自首 prompt 堆为亚 MiB 级 |
| `memory` | +4.57 MiB | cm-memory（+12） | R28 100 条 prompt：16.35 / 30.0 MiB（较基线存活 +10.10；store 常驻） |
| `extensions` | +21.32 MiB | rquickjs/swc/crypto/rusqlite（+333） | — |
| `mcp` | +39.85 MiB | rmcp + extensions 树（+426） | R29 100 次引擎驱动：5.54 / 25.0 MiB（存活 +3.36 / WS +9.49） |
| `context-mode` | 在 `extensions` 之上 +0.0 MiB | rusqlite（已由 `extensions` 链接） | 复用 QuickJS 套件；无独立解释器 |
| `image-tools` | +0.00 MiB | image（+31，已链接） | — |
| `session+tools` | +2.32 MiB | memmap2 | R28 100 条 prompt：11.08 / 26.4 MiB（较基线存活 +4.82） |

MiB = 1024² 字节（R28/R29 REPORT 表以十进制 MB 引用相同样本，约大 5%：memory +10.59 MB、mcp +3.52 MB、context-mode
+10.06 MB 存活增量）。`context-mode` 现在在同一个
`extensions` QuickJS 套件上运行 JavaScript，且不链接独立的解释器。

每个组合中 tui/ratatui/crossterm/phone 包为零（可选性
泄漏检查；`rquickjs` 仅出现在有文档记载的
`extensions`/`mcp`/`context-mode` 载体下）。可选性契约经过真实探测：
此构建未编译的 `.builtin(<name>)` 会使 `build()` 失败并给出
指名 feature 的诊断；仅 sdk 注册 0 个 builtins/tools/commands；
启用的 feature 确实注册（todo → 工具+命令；memory → 工具+命令 +
`<memory-context>` 自动回忆变换）。未被驱动的解释器/VM 组合接近
堆基线——引擎 crate 在链接时和首次使用时计费，而非导入时。空闲 WS 6,208–8,356 KiB（6.1–8.2 MiB），
在所有 15 个组合中热启动 30–43 ms。

## 5. Off-error 策略

| Feature 关闭 | 行为 |
|---|---|
| `tui` | `` `interactive mode` is unavailable: this build was built without the `tui` feature ``；`--mode rpc` 可用；`--list-models` 子串过滤 |
| `extensions` | `pir js`/`__codemode-worker` 缺失 feature；磁盘上的 `-e` 被丢弃并给出 `pir:` 诊断；`builtin:codemode` 未编译；句柄报告无 JS 运行时 |
| `context-mode` | `builtin:context-mode` 未编译；无 `ctx_*` |
| `mcp` / `mcp-sd` | `mcp check/list/login/logout`、`mcp-sd` 缺失 feature；`builtin:mcp` 未编译；`mcp add/remove` 仍写入配置 / `pir mcp-sd` 报告缺少 `mcp-sd`（`cli,mcp` 构建会编译；已测试） |
| `env` / `env-daemon` | 仅依赖后端（无 daemon）：`pir env-daemon` 需要 `env-daemon` / `` `pir env-daemon` is unavailable: this build was built without the `env-daemon` feature ``（退出 1）；`frame`/`decode` 和远程环境客户端仍会编译 |
| `server` / `client` | `pir server` / `pir client` 缺失 feature；`pir::client` 不存在 |
| `session` | 打开/持久化/发现返回 `SESSION_PERSISTENCE_DISABLED`；`--session/--fork` 报告它；`--session-id` 在内存中警告 |
| `skills` | 发现为空 + 一条诊断；prompt 仍会渲染 |
| `sdk` | `pir::sdk` 不存在（无桩）；启用 `sdk` |
| `subagent`/`tool-repair`/`tool-search`/`todo`/`memory` | `builtin:<name>` 报告 “not compiled … feature off” |
| `python` | **完全移除**（无 feature、无 builtin、无 `pir python` 子命令）。`builtin:python` 报告未知 builtin；`pir python …` 不是已知子命令。旧名称从来只在 QuickJS 上运行 JavaScript，因此没有丢失任何可执行内容 |
| `phone` | builtin 不存在；即使在 `full` 中也默认关闭 |
| `provider-*` | 模型被列出；流式返回适配器缺失错误。`openai-completions` 是例外：纯 chat 适配器是核心且始终可用 |
| `cli` | 无 `pir` CLI 二进制（`[[bin]]` 目标需要它）；库保留共享助手，独立的 `pir-minimal` 二进制仍以零 feature 构建 |
| `print` / `rpc` | 关闭时宿主模块不存在；`cli` 总是隐含两者 |
| `export-html` | 仅 `rpc` 的构建在 session 附加之前返回 `` `export_html` is unavailable … without the `export-html` feature `` |
| `tool-read` | `read` 不存在；显式 `--tools read` → `pir: tool 'read' is unavailable: … 'tool-read' feature`；共享约束/path 助手仍会编译 |
| `tool-bash` | `BashTool` 不存在；bash 模块、shell 解析/池和环外 `execute_bash` 保持为核心；显式 `--tools bash` 指名 `tool-bash` |
| `tool-powershell` | `powershell` 不存在；显式 `--tools powershell` 指名 `tool-powershell` |
| `tool-edit` | 编辑工具不存在；当 `tui` 开启时预览引擎仍会编译；显式 `--tools edit` 指名 `tool-edit` |
| `tool-write` | `write` 不存在；显式 `--tools write` 指名 `tool-write` |
| `tool-ls` | `ls` 不存在；显式 `--tools ls` 指名 `tool-ls` |
| `tool-background` | `bg_status`/`bg_abort` 不存在；显式名称报告 `tool-background` |
| `tools` | 全部七个叶子和 `grep-find` 不存在 ⇒ `CORE_TOOL_NAMES` 为空；显式 core 名称报告各自的叶子 feature（`grep`/`find` → `grep-find`）；未知名称静默 |
| `grep-find` | `grep`/`find` 不存在；除非 `--no-fallback`，否则使用系统 grep 回退；显式 `--tools grep` 指名 `grep-find` |
| `image-tools` / `image-protocol` | `read` 报告图像类型/大小但不附加它 / 无半块渲染器；`/image` 和 `terminal.showImages: true` 渲染 `[Image: …]` 文本回退 |
| `brush` | `pir __brush` 缺失 feature；bash 使用外部 shell |

已知策略缺口：无 TUI 宿主接受/忽略 `--tui-mode`；`pir session` 在 `session`
关闭时仍会打印目录/计数；`mcp add/remove` 在无 `mcp` 构建中写入配置——已有记载，但不声称正确。

## 5b. 资源边界

pir 为上游不加限制的事物设置上限。每个上限都会自我宣告——
用户绝不能静默丢失可见信息（PROTOCOL v8 §5）。

| 边界 | 值 | 适用于谁 | 如何宣告 |
|---|---|---|---|
| 临时历史 | 1024 条消息 / 100 000 估算 token | 无存储的 session（`--no-session`、未带 session store 构建的 SDK agent） | `history_trimmed` 事件（每次修剪恰好一次，命名被丢弃/保留的数量以及哪个上限迫使它）、一行 `pir: warning: …`，以及 `get_state` + `get_session_stats` 中的 `historyDroppedMessages` / `historyTrimmed`。持久化 session 绝不会受此窗口限制（其历史是 store + compaction） |
| transcript 窗口（TUI） | 512 条 / 4 MiB（常规模式），有界带（全屏） | 巨大 session 的交互式 transcript | `... (N earlier entries, … to load)` 引导行，加上 `LoadOlder` 分页；全量重绘绝不发出 `3J`，因此终端滚动缓冲不会被清除（见 `docs/tui.md`） |
| 非交互轮次 | `PIR_MAX_TURNS`，默认 1000 | `print` / `rpc` / `server` 运行 | 合成的 `StopReason::Error` 终态，命名该上限及如何提高它 |
| compaction 触发 | `contextWindow − compaction.reserveTokens` | 每个执行 compaction 的宿主 | compaction 生命周期事件 |

## 6. 验证

```bash
bash scripts/feature_matrix.sh            # 125 invocations (89 root + 36 support-crate)
cargo check --lib --no-default-features --features tool-read   # each feature alone
cargo check --lib --no-default-features --features grep-find   # independent search leaf
cargo check --bin pir-minimal --no-default-features            # zero-feature agent
cargo test --no-default-features --test minimal_profile        # end-to-end mock provider
cargo check --bin pir --no-default-features --features cli
cargo check --bin pir --no-default-features --features cli,tool-read
cargo check --bin pir --no-default-features --features cli,grep-find
cargo check --bin pir --no-default-features --features cli,provider-openai
cargo check --bin pir --no-default-features --features cli,tui,provider-openai
cargo test --no-default-features --features cli --test feature_off_surface
```

Smoke 行构建真实的 `pir` 并固定 `--version`、off-errors、print 和 RPC 中编译剔除的 `--tools` 诊断、
`export-html` 的关闭分支，以及 mock-provider 的 print。`cli,tool-read` 固定部分构建：`read` 可用，
其他每个叶子报告自己的缺失 feature 诊断。

## 7. 边界

- `mcp→extensions`、`mcp-sd→mcp`、`context-mode→extensions`、`image-protocol→tui` 是有意为之。七个
  `tool-*` 叶子无依赖；`tools` 正是它们的并集。
