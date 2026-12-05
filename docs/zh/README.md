# pir 文档

pir 是 `pi` 编程智能体的 Rust 重实现。每个页面都自成一体，按你当前的任务挑一篇开始，页面之间互相链接。

## 从这里开始

| 页面 | 内容 |
|---|---|
| [`../../README.md`](../../README.md) | 安装、状态、发布门禁、安全摘要 |
| [verification-floor.md](verification-floor.md) | `--check`：normal 运行的验证底线 |
| [foreman.md](foreman.md) | Foreman 模式：分派、审批、worktree、脱离式运行 |
| [cli.md](cli.md) | 全部子命令与全局参数 |

## 运行智能体

| 页面 | 内容 |
|---|---|
| [tui.md](tui.md) | 终端界面：组件、alt-screen、渲染钩子 |
| [settings.md](settings.md) | 67 个 settings.json 键，按组说明 |
| [environment-variables.md](environment-variables.md) | 全部 `PI_*` / `PIR_*` 变量 |
| [keybindings.md](keybindings.md) | 快捷键 id、设置、默认值 |
| [themes.md](themes.md) | 主题 JSON 与 OKLCH/OKHSL 颜色 |
| [durable-spec.md](durable-spec.md) | 持久化内核：记录、存储、调度 |
| [performance-profiles.md](performance-profiles.md) | `performance.profile` 预设与测量方法 |

## 模型与 Provider

| 页面 | 内容 |
|---|---|
| [models.md](models.md) | models.json、模型目录、思考等级、Claude Code 环境 |
| [providers.md](providers.md) | 凭据优先级、OAuth 与 API key |
| [custom-provider.md](custom-provider.md) | models.json 分层、适配器选择、cost、凭据、虚拟模型路由 |

## 扩展 pir

| 页面 | 内容 |
|---|---|
| [sdk.md](sdk.md) | Rust SDK：快速开始、Builder 与事件参考 |
| [extensions.md](extensions.md) | JS/TS 扩展与 `pi`/`ctx` API |
| [hooks.md](hooks.md) | 钩子覆盖矩阵与投递上限 |
| [skills.md](skills.md) | SKILL.md 格式、发现规则、`/skill:name` |
| [prompt-templates.md](prompt-templates.md) | 模板发现与 `/name` 命令 |
| [codemode.md](codemode.md) | Codemode 沙箱与脚本全局对象 |
| [packages.md](packages.md) | `pir install` / `list` / `remove` 与包布局 |
| [mcp.md](mcp.md) | MCP 配置、`pir mcp`、内置 `sd` 服务端、工具暴露 |

## 内置能力

| 页面 | 内容 |
|---|---|
| [todo-builtin.md](todo-builtin.md) | `todo`：契约、`/todos`、持久化 |
| [memory-builtin.md](memory-builtin.md) | `memory`：内嵌 cm-memory、动作、自动回忆 |
| [context-mode-builtin.md](context-mode-builtin.md) | `context-mode`：`ctx_*` Code Mode + FTS5 知识库 |
| [tool-search-builtin.md](tool-search-builtin.md) | `tool-search`：BM25 延迟工具发现 |
| [tool-repair-builtin.md](tool-repair-builtin.md) | `tool-repair`：工具调用修复流水线 |

## 远程与集成

| 页面 | 内容 |
|---|---|
| [rpc.md](rpc.md) | JSON Lines RPC 接口（协议 v8） |
| [security.md](security.md) | 服务端认证、信任门控、路径约束、远程开关 |
| [phone-server.md](phone-server.md) | 多用户 pi-phone 中继：账号、`/agent` + `/ws`、部署 |
| [runtime-support-matrix.md](runtime-support-matrix.md) | 支持的宿主与运行时组合 |

## 内部实现

| 页面 | 内容 |
|---|---|
| [architecture.md](architecture.md) | 工作区 crate 划分、UI 插件接缝、feature 归属 |
| [FEATURES.md](FEATURES.md) | feature 图、配置档、关闭时报错契约、工具集 |
| [test-harness-map.md](test-harness-map.md) | `tests/*.rs` 如何映射到合并 harness |
| [node-test-suite-audit.md](node-test-suite-audit.md) | `node:*` shim 测试套件的覆盖与缺口 |
| [rustdoc.md](rustdoc.md) | rustdoc 门禁与文档内链接 lint |
| [pgo.md](pgo.md) | PGO 构建配方与测量 |
| [phone-server-performance.md](phone-server-performance.md) | 可重复的 release 压测 |

## 项目历史

| 页面 | 内容 |
|---|---|
| [`../../RESULTS.md`](../../RESULTS.md) | 当前状态、门禁、性能、遗留问题 |
| [`../../MAPPING.md`](../../MAPPING.md) | 模块级 TS → Rust 移植对照表 |
| [upstream-drift-status.md](upstream-drift-status.md) | 上游漂移审计（至 v1.5.2） |
| [system-prompt-audit.md](system-prompt-audit.md) | 系统提示与上游对比、偏差、宿主矩阵 |
