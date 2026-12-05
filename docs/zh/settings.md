# Settings 参考

`pir` 从三个作用域读取 settings，后者覆盖前者：

1. user —— `~/.pi/agent/settings.json`
2. project —— `<cwd>/.pi/settings.json`（受 trust 门控；见 [security.md](security.md)）
3. local project —— 同一个文件，但以 `-l`/`--local` 写入

权威的结构定义是 [`schemas/settings.schema.json`](../../schemas/settings.schema.json)
（67 个顶层键，标注处使用 `deny_unknown_fields` 校验）。本页
按用途分组说明；schema 的 `description` 字段给出了精确
语义。未知键会被保留而非拒绝，MCP server 配置内部除外。

## 模型与思考

| 键 | 用途 |
|---|---|
| `defaultProvider`, `defaultModel` | 默认 provider/模型 id |
| `enabledModels` | 模型范围（同 `--models`） |
| `defaultThinkingLevel` | `off`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max` |
| `modelThinkingLevels` | 按模型覆盖 thinking level |
| `thinkingBudgets` | 每个 thinking level 的 token 预算 |
| `hideThinkingBlock` | 在对话记录中折叠推理内容 |
| `showCacheMissNotices` | 显示 cache-miss 提示 |

## 工具

| 键 | 用途 |
|---|---|
| `tools` | 按工具的执行设置。`commandTimeoutMs`（默认 120000；`0` 恢复上游的“无默认超时”），`broadSearchGuard`（默认 true） |
| `defaultTools` | 默认工具选择（同 `--tools`） |
| `performance` | `profile: "balanced" \| "efficient"` 及其覆盖项（[performance-profiles.md](performance-profiles.md)） |
| `npmCommand` | 用于 npm 查找/安装的 argv 形式 |
| `doubleEscapeAction` | 双击 Escape 的行为 |

## Session 与存储

| 键 | 用途 |
|---|---|
| `sessionDir` | Session 根目录覆盖 |
| `sessionRetention` | `maxAgeDays` / `maxSessions` / `maxBytes`（驱动 `pir sessions prune`） |
| `compaction` | 自动 compaction 阈值 |
| `branchSummary` | 分支摘要行为 |
| `queueMode`, `steeringMode`, `followUpMode` | 输入排队（`one-at-a-time` 与 `all`） |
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
| `transport` | Provider transport 调优 |
| `retry` | 重试策略（`maxRetries`、延迟上限、`timeoutMs`） |
| `httpProxy`, `httpIdleTimeoutMs` | HTTP 代理与空闲超时 |
| `websocketConnectTimeoutMs`, `websockets`, `cacheWarming` | WebSocket 与 cache-warming 控制 |
| `sessionShareDestination` | 共享 session 的去向 |

## 终端与 TUI

| 键 | 用途 |
|---|---|
| `theme` | 主题名称或路径 |
| `tuiMode` | 全屏与内联模式 |
| `fullscreenExitOutput`, `fullscreenScrollbar`, `fullscreenCopyOnSelect`, `fullscreenWheelScrollLines` | 全屏行为 |
| `keybindings` | 按键绑定覆盖（[keybindings.md](keybindings.md)） |
| `terminal` | 终端能力覆盖 |
| `images` | 内联图像限制与缩放 |
| `markdown` | Markdown 渲染选项 |
| `editorPaddingX`, `outputPad`, `autocompleteMaxVisible`, `showHardwareCursor` | 编辑器/布局 |
| `externalEditor`, `shellPath`, `shellCommandPrefix`, `shellPool` | Shell 与编辑器集成 |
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
| `memory` | `memory` builtin 的存储策略（[memory-builtin.md](memory-builtin.md)） |
| `codemode` | `codemode` 沙箱限制（[codemode.md](codemode.md)） |
| `treeFilterMode` | `/tree` 过滤 |

## 环境变量覆盖

许多键都有对应的 `PIR_*` 环境变量，其优先级高于文件——见
[`environment-variables.md`](environment-variables.md)。
