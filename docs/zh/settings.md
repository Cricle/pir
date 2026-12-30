# Settings 参考

`pir` 从三个作用域读取 settings，后者覆盖前者：

1. user —— `~/.pi/agent/settings.json`
2. project —— `<cwd>/.pi/settings.json`（受 trust 门控；见 [remote.md](remote.md#安全模型)）
3. local project —— 同一个文件，但以 `-l`/`--local` 写入

权威的结构定义是 [`schemas/settings.schema.json`](../../schemas/settings.schema.json)
（除 `$schema` 外 68 个顶层键，标注处使用 `deny_unknown_fields` 校验）。本页
按用途分组说明；schema 的 `description` 字段给出了精确
语义。未知键会被保留而非拒绝，MCP server 配置内部除外。

## 模型与思考

| 键 | 用途 |
|---|---|
| `$schema` | 可选的编辑器 schema 指针；pir 忽略 |
| `defaultProvider`, `defaultModel` | 默认 provider/模型 id |
| `enabledModels` | 模型范围（同 `--models`） |
| `defaultThinkingLevel` | `off`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max` |
| `modelThinkingLevels` | 按模型覆盖 thinking level |
| `thinkingBudgets` | 每个 thinking level 的 token 预算 |
| `hideThinkingBlock` | 在对话记录中折叠推理内容 |
| `notices.cacheMisses` | 响应重新计费大部分 prompt cache 时给出提示 |
| `notices.cacheWarming` | 显示 cache warming 请求的开销 |
| `notices.compactionCosts` | 显示 compaction 与 branch summary 的开销 |
| `notices.reasoningDrops` | provider 丢弃请求中的 reasoning 条目时给出提示 |

`showCacheMissNotices` 是 v1.6.1 之前的写法：每次加载时展开到四个
`notices.*` 开关（`notices` 中已设置的键优先），随后被删除。四个开关默认均为
`false`。

## 工具

| 键 | 用途 |
|---|---|
| `tools` | 按工具的执行设置。`commandTimeoutMs`（未设置/`0` = 无默认超时，与上游一致），`broadSearchGuard`（默认 true） |
| `defaultTools` | 默认工具选择（同 `--tools`） |
| `performance` | `profile: "balanced" \| "efficient"` 及其覆盖项（[settings.md](#性能预设)） |
| `npmCommand` | 用于 npm 查找/安装的 argv 形式 |
| `doubleEscapeAction` | 双击 Escape 的行为 |

## Session 与存储

| 键 | 用途 |
|---|---|
| `sessionDir` | Session 根目录覆盖 |
| `sessionRetention` | `enabled`（默认 false，启动时运行）、`maxAgeDays`（30）、`maxSessions`（500）、`maxBytes`（2 GiB）——驱动 `pir sessions prune` |
| `compaction` | `enabled`（true）、`reserveTokens`（16384）、`keepRecentTokens`（20000）、按精确 `provider/modelId` 键入的 `modelOverrides` |
| `branchSummary` | `reserveTokens`（16384）；`skipPrompt`（false）跳过 "Summarize branch?" 提示并默认不做摘要 |
| `queueMode`, `steeringMode`, `followUpMode` | 输入排队（`one-at-a-time` 与 `all`）；`steeringMode` 与 `followUpMode` 默认 `one-at-a-time` |
| `checkpoint`（通过 `checkpoint` 子命令） | 每 session 的文件 checkpoint 策略 |

## 资源

| 键 | 用途 |
|---|---|
| `packages` | 已安装 package 来源 |
| `extensions` | Extension 启用/禁用条目 |
| `disabledBuiltinExtensions` | 要跳过的 builtin |
| `defaultDisabledPackagesEnabled` | 选择启用 pir 默认保持关闭的 package（`@malinamnam/pi-phone`）；**仅限全局作用域** |
| `skills`, `prompts`, `themes` | 资源路径列表 |
| `enableSkillCommands` | 注册 `/skill:<name>` |
| `extensionLimits` | 按 extension 的资源限制（项目 settings 无法放宽） |

## Transport 与 providers

| 键 | 用途 |
|---|---|
| `transport` | Provider transport 调优（默认 `auto`） |
| `retry` | 重试策略：`enabled`（true）、`maxRetries`（3）、`baseDelayMs`（2000，指数退避 2s/4s/8s）、`maxAgentDelayMs`（60000），以及 `provider.timeoutMs` / `provider.maxRetries` / `provider.maxRetryDelayMs`（60000）；`maxDelayMs` 已弃用，改用 `provider.maxRetryDelayMs` |
| `httpProxy`, `httpIdleTimeoutMs` | HTTP 代理与空闲超时 |
| `websocketConnectTimeoutMs`, `websockets`, `cacheWarming` | WebSocket 与 cache-warming 控制（`cacheWarming` 默认 `idle`） |
| `sessionShareDestination` | 共享 session 的去向 |

## 终端与 TUI

| 键 | 用途 |
|---|---|
| `theme` | 主题名称或路径 |
| `tuiMode` | 全屏与内联模式 |
| `fullscreenExitOutput`, `fullscreenScrollbar`, `fullscreenCopyOnSelect`, `fullscreenWheelScrollLines` | 全屏行为 |
| `keybindings` | 按键绑定覆盖（[tui.md](tui.md#快捷键)；用 `/keys` 或 `/keys check` 检查实时映射） |
| `terminal` | 终端能力覆盖：`showImages`（true）、`imageWidthCells`（60）、`clearOnShrink`（false）、`showTerminalProgress`（false）、`hyperlinks`、`images`、`trueColor` |
| `images` | `autoResize`（true；缩至最大 2000x2000）、`blockImages`（false；不向 provider 发送图片） |
| `markdown` | `codeBlockIndent`、`mermaid`（默认 `streaming`） |
| `editorPaddingX`, `outputPad`, `autocompleteMaxVisible`, `showHardwareCursor` | 编辑器/布局 |
| `externalEditor`, `shellPath`, `shellCommandPrefix`, `shellPool` | Shell 与编辑器集成（`shellPool`：一个长生命周期的池化 shell 跨调用复用，命令在子 shell 中隔离） |
| `quietStartup`, `collapseChangelog` | 启动时的噪音 |

## Trust 与遥测

| 键 | 用途 |
|---|---|
| `defaultProjectTrust` | 不受信任项目的默认值 |
| `deviceId`, `trackingId` | 遥测身份 |
| `enableInstallTelemetry`, `enableAnalytics` | 匿名遥测启用选项 |
| `warnings` | 警告抑制 |
| `lastChangelogVersion` | Changelog 记录 |

## Builtins

| 键 | 用途 |
|---|---|
| `memory` | `memory` builtin 的存储策略（[builtins.md](builtins.md#memory)） |
| `codemode` | `codemode` 沙箱限制（[extensions.md](extensions.md#code-mode)） |
| `treeFilterMode` | `/tree` 过滤 |

## 性能预设

`thinkingBudgets` 设置每个思考级别的 token 预算
（`minimal`/`low`/`medium`/`high`），转发给接受 thinking-budget 字段的 provider；
未设置时使用各 adapter 自己的默认值。

`performance.profile` 选择 `balanced`（默认）或 `efficient`。`efficient` 面向
成本/延迟敏感的无人工运行，选中以下默认值（每项都可覆盖）：

| 设置 | Efficient 默认 |
|---|---:|
| `toolResultMaxBytes` | 24 KiB |
| `read`/`bash` 输出上限 | 1,000 行 / 24 KiB |
| `softTurnBudget` | 24 回合 |
| `hardTurnBudget` | 48 回合 |
| `maxTotalTokens` | 250,000 |
| `subagentMaxTurns` | 100 |
| `subagentMaxTotalTokens` | 100,000 |
| `contextFilesMaxBytes` | 64 KiB |
| bash 命令超时 | 30 秒 |
| broad-search guard | 所有预设都开 |

三种选择方式，作用范围递增：

| 位置 | 方式 | 是否影响输出上限？ |
|---|---|---|
| 单次调用 | `pir --perf-profile efficient …` | 是 |
| 单进程 | `PIR_PERF_PROFILE=efficient pir …` | 是 |
| 单项目 | settings.json 的 `"performance": {"profile": "efficient"}` | **否** |

settings 文件形式只选择回合、token 与上下文预算，不影响工具输出上限，因为这些
上限在 settings 文件解析之前由 CLI 层应用。需要同时缩小工具输出时设置
`PIR_TOOL_OUTPUT_MAX_*`。

`efficient` 的隐式工具选择是上游核心四个（`read`、`bash`、`edit`、`write`）；
其他已注册工具仍可通过 `--tools`、`tool_search`、MCP 或嵌套调用到达。
`tools.broadSearchGuard`（默认 `true`）拒绝全文件系统搜索；只有工作流确实需要时
才设为 `false`。

`<rules>` 与上游 pi 1.8.0 一致：工具 guidelines 加两条固定结尾。pir 独有的条目
（字面路径、广域搜索、最终自检）已移除——对应门禁在工具自身。
`performance.promptCache`（默认 `auto`，可选 `off`）控制 OpenAI 兼容 provider
是否收到缓存提示。

`PIR_READ_BEFORE_EDIT` 控制读前账本；未设置即 `off`（上游 pi 没有该门），显式设置
才启用：

| 值 | 行为 |
|---|---|
| `off` *（默认）* | 不检查 |
| `warn` | 警告后继续 |
| `edit-partial` | 部分/陈旧/从未读：edit 警告；`write` 严格 |
| `edit-warn` | 部分读与陈旧读都警告；`write` 严格 |
| `enforce` | 每次 edit 都要求完整、最新的读 |

软回合预算只注入一次性的收敛指令，从不写入会话记录。硬回合与 token 预算用可识别
的 `StopReason::Error` 终止未完成运行，截断的运行不会被报告为成功。
`subagentMaxTurns` / `subagentMaxTotalTokens` 约束每个子运行，且不替代单次运行
预算——子运行在两者中较低的限制处停止。

## 环境变量覆盖

许多键都有对应的 `PIR_*` 环境变量，其优先级高于文件——见
[`environment-variables.md`](environment-variables.md)。
