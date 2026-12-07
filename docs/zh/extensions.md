# 扩展

扩展是 JS/TS 模块，可以添加工具、斜杠命令、UI、provider 与事件处理器。pir 在
内嵌 QuickJS 上运行它们，并用 SWC 转译——运行时不需要 Node/npm——同时用 Rust
实现了它们用到的 Node 表面（`node:fs`、`node:path`、`child_process`、`zlib`、
`http`、`sqlite` 等）。

用 `-e <path>`（文件或目录）加载。发现路径还包括：

- `<agentDir>/extensions`
- `<cwd>/.pi/extensions`（受信任门控）
- 已安装的包（见 [`customization.md`](customization.md#包)）

`--no-extensions` 关闭全部发现；显式 `-e` 仍会加载。`--only-builtin` 是默认发现与
`--no-extensions` 之间的快速路径：只加载 Rust 内置能力（以及显式命名的
`builtin:<name>`），完全不启动 QuickJS。

## 信任边界

扩展不是操作系统沙箱。已加载的 JS/TS 扩展可以使用 Rust 实现的
`node:fs`、`child_process`/`ctx.exec`、可联网模块和 `resources_discover`；这些能力
不能替代 allow-list 或容器边界。不要在拥有凭据或敏感文件访问权的进程里自动加载
不受信任的包。处理不受信任的 prompt 时使用 `--no-extensions`/`--only-builtin`，并把
`resources_discover` 返回的路径视为扩展提供的输入，而不是可信的工作区路径。下面的
运行时限制只约束部分分配和调用预算，不会撤销操作系统权限，也不能让阻塞的宿主
系统调用可取消。

## 形态

```ts
export default function (pi) {
  pi.registerTool({
    name: "roll",
    description: "掷骰子",
    parameters: {
      type: "object",
      properties: { sides: { type: "number", description: "面数" } },
      required: ["sides"],
    },
    async execute(_id, params, signal, onUpdate, ctx) {
      const value = 1 + Math.floor(Math.random() * params.sides);
      return { content: [{ type: "text", text: String(value) }] };
    },
  });

  pi.registerCommand("roll", { handler: async (args, ctx) => { /* ... */ } });

  pi.on("before_provider_request", async (event, ctx) => { /* 修改 payload */ });
  pi.on("session_start", async (_event, ctx) => {
    await ctx.ui.notify("hello", "info");
  });
}
```

工具参数 schema 在加载时校验。`pi.on(event, handler)` 对已知事件注册表是
fail-closed：未知事件名在加载时抛 `TypeError`。自定义事件用 `pi.events.on`。

## `pi` API

| 方法 | 用途 |
|---|---|
| `registerTool` | 添加模型可见工具（`defaultActive`、`exposure`） |
| `registerCommand` | 添加斜杠命令，可带参数 |
| `registerMessageRenderer` / `registerEntryRenderer` / `registerMarkdownTransformer` | 自定义记录渲染 |
| `registerProvider` / `registerVirtualModel` | 添加或路由模型（见 [`providers.md`](providers.md#虚拟模型)） |
| `registerShortcut` | 绑定快捷键 |
| `registerFlag` | 添加 CLI 参数；由 `pir --help-extensions` 列出，普通 `--help` 不会执行扩展代码 |
| `registerMCPServer` | 添加 MCP 服务 |
| `events.on` / `events.emit` | 仅 JS 运行时的事件总线 |

`pi.events` 与原生 Rust 事件服务是分开的：JS 发出的事件不会到达原生订阅者，
反之亦然。

## `ctx` API

- `ctx.model`、`ctx.thinkingLevel`、`ctx.hasUI`、`ctx.isProjectTrusted()`。
- `ctx.ui.*` — `select` / `confirm` / `input` / `editor` 对话框（可带请求级
  `timeout`）、`notify`、`setTitle`、`setWidget`、`setStatus`、`getEditorText`、
  `setEditorText`、`setFooter`、`setHeader`、`setTheme`、`onTerminalInput`、
  `custom` 覆盖层。
- `ctx.newSession` / `fork` / `navigateTree` / `switchSession` / `reload` /
  `waitForIdle`。
- `ctx.executeTool(name, params, { background: true })` — 嵌套、有深度上限的工具
  调用。带 `background` 时，await 到的是带调用 id 的占位信封，真实结果稍后以
  同一 `toolCallId` 的 `tool_result` 事件到达。
- `ctx.compact(options)`、`ctx.abort()`、`ctx.exec`（带 abort 的宿主 exec）。
- `ctx.sessionManager` — 标量 getter（`getSessionId`、`getSessionPath`、
  `getCwd`、`getLeafId`、`getHeader`、`getLabel`）很便宜；集合 getter
  （`getEntries`、`getTree`、`getBranch`、`getChildren`、`getSessions` 等）会解析
  完整快照，按会话指纹缓存。

`setEditorComponent` 只做记账：pir 的编辑器是原生 Rust 组件，没有字节级编辑器
工厂接缝。

## 钩子

钩子接收 `(event, ctx)`，按注册顺序运行。宿主有两个面——JS（`pi.on`）与原生
Rust 插件——多数事件同时投递。能力缩写：**O** 观察、**M** 原地修改 payload、
**T** 转换宿主应用的结果、**B** 阻止/取消、**R** 替换请求 payload。

常见事件分组：

| 区域 | 事件 |
|---|---|
| 会话生命周期 | `session_start`、`session_info_changed`、`session_before_switch`、`session_before_fork`、`session_before_compact`、`session_compact`、`session_compact_failed`、`session_shutdown`、`session_before_tree`、`session_tree` |
| 上下文与提示 | `context`、`context_with_system`、`before_agent_start`、`input`、`before_provider_request`、`before_provider_headers`、`after_provider_response`、`provider_stream_event`、`cache_warming_decision` |
| Agent 与回合 | `agent_start`、`agent_end`、`agent_before_settle`、`agent_settled`、`turn_start`、`turn_end`、`message_start`、`message_update`、`message_end` |
| 工具 | `tool_execution_start`、`tool_execution_update`、`tool_execution_end`、`tool_call`、`tool_result`、`user_bash` |
| 模型与 UI | `model_select`、`thinking_level_select`、`terminal_input`、`ui_prompt_start`、`ui_prompt_end` |
| 会话桥 | `queue_update`、`compaction_start`、`compaction_end`、`auto_retry_start`、`auto_retry_end`、`bash_execution_update`、`background_tool_end` |
| 资源 | `project_trust`、`resources_discover`、`mcp_servers_change` |

投递限制：

- `SessionEvent` 桥：每个会话一条有序队列（64 条；溢出丢最新，派发上限 10 秒）。
- `message_update`：每个面一条有界队列（16 个 delta）；派发失败记录并跳过。
- `ui_prompt_start` / `ui_prompt_end` 按面、每个对话框一次。
- `before_agent_start` 使用更短的预算（默认 10 秒）；超时后运行继续并给出警告，
  回复被丢弃。

完整事件矩阵、精确能力与对上游的有意偏差由 `tests/hook_coverage.rs` 机器校验，
并归档在 [`archive/superseded/hooks.md`](archive/superseded/hooks.md)。

## Code Mode

`codemode` 内置能力给模型一个沙箱 QuickJS 脚本，唯一桥是
`await executeTool(name, params)`。嵌套调用走与普通工具调用相同的钩子、调度器、
变更锁、abort 信号与深度上限。

- 默认在 `pir __codemode-worker` 子进程运行（崩溃隔离）；
  `PIR_CODEMODE_WORKER=0` 改用线程。
- 限制：`PIR_CODEMODE_TIMEOUT_MS`、`PIR_CODEMODE_MAX_OUTPUT_CHARS`、
  `PIR_CODEMODE_MAX_OUTPUT_ITEMS`，以及 `codemode.sandboxMemoryMb`（默认
  128 MiB，`PIR_CODEMODE_MEMORY_MB`，`0` = 不设上限）。
- 上游辅助全局（`ALL_TOOLS`、`searchTools()`、`describeTool()`、`store()`、
  `load()`）尚未暴露。
- `pi.registerProvider` 也会注册分类器与图像模型（`openrouter-images`、
  `typesafe-system-one`、`openai-decisions`、
  `cloudflare-workers-ai-system-one`）；扩展可调用
  `models.generateImages` / `models.classify`。

## 资源限制

扩展共享一个 QuickJS 运行时。pir 限制资源，让失控扩展只失败自己的调用，而不拖垮
宿主：

| 设置（`extensionLimits`） | 环境变量覆盖 | 默认 | 含义 |
|---|---|---|---|
| `memoryMb` | `PI_EXT_MEMORY_MB` | 128 MiB | QuickJS 堆上限；`0` 关闭 |
| `stackMb` | `PI_EXT_STACK_MB` | 16 MiB | JS 栈；超过 16 的值钳制到 16 |
| `gcThresholdMb` | `PI_EXT_GC_THRESHOLD_MB` | QuickJS 默认 | GC 阈值 |
| `callTimeoutMs` | `PI_EXT_CALL_TIMEOUT_MS` | 30000 | 事件派发与工具执行的每次调用超时 |
| `hookTimeoutMs` | `PI_EXT_HOOK_TIMEOUT_MS` | 1800000 | 保留前缀钩子调用的超时 |
| `beforeAgentStartTimeoutMs` | `PI_EXT_BEFORE_AGENT_START_TIMEOUT_MS` | 10000 | `before_agent_start` 预算；超时后放弃该次派发并继续运行 |

**仅全局作用域。** 引擎读取 `<agentDir>/settings.json` 与 `PI_EXT_*`；项目
`.pi/settings.json` 无论是否受信任都不能放宽这些限制。`/reload` 会重新应用限制。
`pir js` 是例外：它使用 `PIR_JS_MEMORY_MB`，不读 `extensionLimits`。

失控处理器无法卡住宿主：每次调用超时会中断 JS 执行，后台 promise 续体在宿主命令
排队约 100 ms 后被抢占，`/reload` 会释放被丢弃代的子进程、worker 线程、进行中的
fetch、服务、socket、watcher 与文件描述符。

## 原生优先

当 Rust 内置能力与 JS 包同时出现在 `subagent`、`mcp`、`codemode`、
`tool-search`、`todo` 或 `context-mode` 的加载计划中时，JS 条目会被丢弃，只运行
Rust 实现。`tool-repair` 与 `phone` 有单面规则，原因相同：两份会重复生效。
`PIR_PREFER_NATIVE=0` 为六个完整移植对恢复上游的 first-wins 行为。

`@malinamnam/pi-phone` 会安装并列出，但**默认跳过**：它启动本地 web 服务，每次
启动约消耗 14 MB QuickJS 堆。用**全局**设置
`defaultDisabledPackagesEnabled: true`，或用 `-e` 显式命名该包来启用。

## 调试

- `PI_TIMING=1` 为每个启动阶段向 stderr 输出一行
  `pir-timing: <phase>: <ms>ms`。
- `PIR_EXT_BYTECODE=0` 强制 shim 走源码路径，而不是内嵌 AOT 字节码——编辑 shim
  时使用。
- `PIR_EXT_SHIM_SRC=1` 从 checkout 读取虚拟 shim 源码；配合
  `PIR_EXT_BYTECODE=0` 构成编辑循环。
- `PIR_EXT_BYTECODE_CACHE=0` 关闭磁盘转译模块缓存。
- `/reload` 移除旧工具与渲染器后重新执行扩展。

内部实现——原生桥、字节码缓存、模块解析、队列边界——归档在
[`archive/superseded/extensions-internals.md`](../archive/superseded/extensions-internals.md)。

## 另见

- [`customization.md`](customization.md) — 技能、提示词模板、包。
- [`providers.md`](providers.md) — 自定义 provider 与虚拟模型。
- [`builtins.md`](builtins.md) — 原生移植。
- [`sdk.md`](sdk.md) — 在 Rust 中嵌入。
