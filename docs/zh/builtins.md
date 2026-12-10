# 内置能力

pir 把上游扩展包的原生 Rust 移植编译在 cargo feature 之后。每个内置能力注册与其
替代的包相同的工具/命令表面，因此已安装的 JS 包可以换成原生实现，而无需改动提示
词或设置。

| 内置能力 | Feature | 默认 | 注册内容 |
|---|---|---|---|
| `subagent` | `subagent` | 开 | `subagent` 工具 |
| `mode` | `mode` | 开 | `/mode`、`/approvals`、分道选择、模式面板 —— 模式**宿主** |
| `foreman` | `foreman` | 开 | `foreman` 模式定义、`/foreman`、`ctrl+shift+m`、`pir foreman` |
| `plan` | `plan` | 开 | `plan` 模式定义、`submit_plan`、`/plan`、`ctrl+shift+n` |
| `mcp` | `mcp` | 关 | MCP 客户端与 `mcp` 工具 |
| `codemode` | `extensions` | 关 | `codemode` 沙箱工具 |
| `context-mode` | `context-mode` | 关 | 十二个 `ctx_*` 工具、两个钩子 |
| `tool-search` | `tool-search` | 关 | `tool_search` |
| `tool-repair` | `tool-repair` | 关 | 无工具；修复 assistant 消息与请求 |
| `todo` | `todo` | 开 | `todo` 工具、`/todos`、dock 组件 |
| `memory` | `memory` | 关 | `memory` 工具、`/memory`、自动回忆 |
| `phone` | `phone` | 关 | 手机中继客户端 |

模式家族故意是三个内置能力。`mode` 持有唯一的那份状态 —— 当前模式、审批队列、
journal、执行契约、`mode`/`mode_phase` 状态栏单元格、band 与面板；`foreman` 与
`plan` 则是普通插件，各自贡献一条*模式定义*：label、只读工具白名单、prompt 段、
初始 phase。引擎代码不提这两个 label，所以第三方原生插件用
`ctx.register_mode(…)` 就能定义自己的模式，并通过 `/mode <label>` 进入。
`mode` feature 会拉起两个插件；禁用 `plan` 后 `/mode plan` 报未知模式而
`/mode foreman` 照常工作，反之亦然。

启用/禁用：`--only-builtin`（不加载 JS 扩展）、`--no-extensions`（JS 与内置都不
加载），或设置 `disabledBuiltinExtensions: ["todo", …]`。默认计划就是“开”的那几
行；`mcp` 在 `mcp.json` 定义了服务器后自动加入，“关”的内置能力需显式点名才加
入 —— `-e builtin:<名称>`，或对拥有该工具的 builtin 用 `--tools <工具>` /
`defaultTools`。裁剪构建会报告“未编译”诊断，而不是静默缺失。内置能力是
`replaceable`：用户扩展注册同名工具或命令时，内置实现会让位。

## `todo`

基于会话记录的任务列表。一个 `todo` 工具，动作 `create`、`update`、`batch`、
`list`、`get`、`delete`、`clear`。`batch` 按顺序原子应用 `create`/`update`/
`delete`/`clear` 数组（上限 100），让模型一次请求里完成一个任务并开始下一个。
`delete` 做墓碑，历史 `blockedBy` 边仍可解析；`clear` 重置 id 计数器。状态转换：
`pending` ↔ `in_progress` → `completed` → `deleted`。

状态持久化在会话记录本身：每次调用把完整变更后快照放进 `details`，重放取最后一条
匹配的 `todo` 结果。压缩保留最新幸存快照；把全部结果都裁掉的切分会重置为空。
交互式 `/todos` 覆盖层支持选择/展开/推进/删除，dock 组件显示截断摘要
（`ctrl+shift+t` 切换单行计数）。限制：每会话 1,000 个任务、每任务 16 KiB
metadata、每批 100 项。

## `memory`

把 cm-memory 引擎（`cm-memory` crate）内嵌为原生 Rust，不启动外部 `cm` 进程。
一个 `memory` 工具，`action` 名称与 `cm` CLI 一致——`init`、`append`、`remember`、
`recall`、`context`、`search`、`brief`、`pack`、`get`、`scan`、`status`、`frame`、
`claim`、`release`、`finish`、`feedback`、`govern`、`audit`、`conflicts`、
`similar`、`merge`、`forget`、`purge`、`explore`、`wiki`、`absorb`、
`checkpoint`、`reindex`、`verify`、`doctor`、`import`、`export`、`skill`、
`version`、`help`。`/memory` 接受与 `cm` CLI 相同的参数。

存储策略（`settings.memory.store`）：

| 值 | 路径 |
|---|---|
| `session`（默认） | `<session-dir>/cm`，同一 cwd 的所有会话共享 |
| `workspace` | `<project-root>/cm`（团队共享；`cm` CLI 可读） |
| `agentDir` | `<agent-dir>/memory/<fnv1a64(project-root)>/cm`（个人） |
| `path` | 显式 `memory.path` 文件 |

自动回忆（`memory.autoRecall`，默认开）：问题与长提示得到 `cm brief`（默认 600
token / 3 条）；短编辑提示不注入；短续接提示只注入活动任务 frame。注入块会做 XML
转义并标记为不可信。`memory.autoBrief`（默认关）把稳定 frame 摘要注入系统提示词。
写入是显式的：除了写入后的检查点（`checkpointOnSettle`），不会自动写。

## `context-mode`

Think-in-code 执行加 FTS5 知识库。模型写 JavaScript/TypeScript，在内嵌 QuickJS
沙箱运行；只有 stdout 进入会话记录。十二个工具：`ctx_execute_tool`、`ctx_execute`、
`ctx_execute_file`、`ctx_batch_execute`、`ctx_batch`、`ctx_index`、`ctx_search`、
`ctx_resume`、`ctx_fetch_and_index`、`ctx_stats`、`ctx_purge`、`ctx_doctor`。

两个钩子，默认都开：

- `tool_call` 阻止 `curl`/`wget`/`Invoke-WebRequest`，以及超过 64 KiB 的单文件
  非图片 `cat`/`head`/`tail`/`read`，并提示改用 `ctx_fetch_and_index` /
  `ctx_execute_file`。
- `tool_result` 把超过 20 KiB 的最终文本结果按会话来源索引，供 `ctx_search` 回忆。

保留按会话计算：2,000 条 journal / 32 MiB / 7 天，4,000 个 chunk / 64 MiB，
项目级 fetch 缓存 256 条 / 64 MiB。`ctx_stats` 与 `ctx_doctor` 报告限制与当前
会话用量。`PIR_CONTEXT_MODE_ROUTING=0` 关闭路由；
`PIR_CONTEXT_MODE_INDEX_RESULTS=0` 关闭自动索引。

## `tool-search`

对“可调用但尚未激活”的工具（`codemode` 与 `deferred` 暴露）做 BM25 发现。一个
`tool_search` 工具，参数 `query` 与可选 `limit`（默认 8）。匹配会写入会话活动集，
因此同一次运行的下一请求即可调用。没有匹配是成功，返回空 `loaded` 列表，不是
错误。该工具从不默认激活：点名（`--tools tool_search` / `defaultTools`）才会
激活，或由 MCP 的 `deferred` 层自动激活。

## `tool-repair`

不注册工具、命令或参数。它在 assistant 工具调用被持久化并重发之前修复畸形调用：

1. GLM token 泄漏剥离。
2. Anchor-bleed 剥离。
3. 语法泄漏恢复/剥离。
4. 按真实工具 schema 做 live-schema 修复（改别名、数字字符串转换、删除未知字段）。
5. Phantom `toolUse` 规范化。

`before_provider_request` 处理器还会为 `anchorBleedModels` 中的模型剥离请求
payload 里的 anchor-bleed 文本。无法修复的调用保留原始错误。调试日志：
`PI_TOOL_REPAIR_DEBUG`（每次修复一行 stderr）。配置：
`<agent-dir>/extensions/pi-tool-repair.json`。

## `subagent`、`mode`、`mcp`、`codemode`、`phone`

- **`subagent`** — `subagent` 工具，用于单个/链式/并行子会话；foreman 与 plan
  模式的委派接缝。见 [`foreman.md`](foreman.md)。

  交互式 TUI 中，子代理**默认在后台运行**：调用立刻返回占位结果，真实结果在
  该运行收尾后以 follow-up 消息到达，父回合因此不会被卡住。需要同回合拿到结论
  时显式传 `"background": false`。无法 detach 的宿主（print、借用 hook 的宿主）
  自动回退为前台执行，而不是报错。`ctrl+shift+s` 把 transcript 切到某个运行的
  完整对话；`ctrl+o` 在主 transcript 里展开该运行的正文。

  两个代理还有自己的消息通道：父侧的 `send_to_agent` 可以给运行中的子代理下
  指令，子代理的 `send_to_parent` 可以在运行中回报。两者都排队到**接收方自己的
  session** 上——`steer` 在它下一次模型请求前送达，`followUp` 在它本会停下时
  送达——所以消息是真正的输入，不是工具侧的假回显。每次往返都记录在该运行的
  看板上，并在子代理视图里渲染成协调线程。若某个 agent 用 `tools:` 收窄了工具
  集，需要自己列出 `send_to_parent`：allowlist 是硬性能力闸门，不会被隐式放宽。
- **`mode`** — 模式*宿主*：`/mode <label>|normal|auto`、`/approvals`、首次
  提示分道、`MODE:`/`PHASE:` 状态栏单元格、活动带与面板。它自身不定义任何模式。
  活动带读作 `Foreman · delegating · …`（模式此刻在做什么），不是页脚
  `MODE:`/`PHASE:` 单元格的复制。见 [`foreman.md`](foreman.md)。
- **`foreman`** — 作为插件的路由模式：一条带委派契约的 `ModeDefinition`、
  `/foreman` 路由设置、`ctrl+shift+m` 打开面板。见 [`foreman.md`](foreman.md)。
- **`plan`** — 作为插件的调查模式：只读 `ModeDefinition`、`submit_plan` 出口
  工具、`/plan status|panel|clear`、`ctrl+shift+n` 打开面板，以及
  `<session>.plan.json` 计划存档。这个原生模式**取代第三方 `pi-plan` 包**：
  不识别 `pi-plan` 的 `[DONE:n]` 标记，计划步骤就是侧车里的 `tasks`。见
  [`foreman.md`](foreman.md#plan-of-record)。
- **`mcp`** — MCP 服务客户端与工具暴露。见 [`mcp.md`](mcp.md)。
- **`codemode`** — 沙箱 QuickJS 脚本，唯一桥是
  `await executeTool(name, params)`。默认在 worker 进程运行
  （`PIR_CODEMODE_WORKER=0` 用线程）；限制为 `PIR_CODEMODE_TIMEOUT_MS`、
  `PIR_CODEMODE_MAX_OUTPUT_CHARS`、`PIR_CODEMODE_MAX_OUTPUT_ITEMS` 与
  `codemode.sandboxMemoryMb`（默认 128 MiB）。见 [`extensions.md`](extensions.md)。
- **`phone`** — 中央中继的原生客户端。见 [`remote.md`](remote.md#手机中继)。

## 另见

- [`settings.md`](settings.md) — `disabledBuiltinExtensions`、`memory`、
  `codemode`、`extensionLimits`。
- [`extensions.md`](extensions.md) — 编写或替换扩展。
- [`archive/superseded/`](archive/superseded/) — 完整内部规范与上游偏差表。
