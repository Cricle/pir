# 扩展

扩展是 JS/TS 模块，可以添加工具、斜杠命令、UI、provider 与事件处理器。pir 在
内嵌 QuickJS 上运行它们，并用 SWC 转译——运行时不需要 Node/npm——同时用 Rust
实现了它们用到的 Node 表面（`node:fs`、`node:path`、`child_process`、`zlib`、
`http`、`sqlite` 等）。

### JIT 现状

引擎是 `quickjs-jit` 发行版：带有版本化的 JIT ABI，默认仍跑 QuickJS-NG
解释器。编译后端**已经可用**：`js-jit` cargo feature 负责编进来，`PIR_EXT_JIT=1`
负责在进程里启用；默认构建两者都不开。

**对迁移用户真正有意义的对比是 Node**——上游 pi 就是在 Node/V8 上跑扩展。本机
实测：用 `pir install` 装一个真实插件（`pi-tool-repair` 0.3.10），对 mock provider
跑一轮脚本化对话（预热、3 次取中位；峰值 RSS 取自子进程的 `PeakWorkingSetSize`）：

| 引擎 | 峰值 RSS | 启动→首条输出 | 两轮 settle |
|---|---|---|---|
| Node（pi，V8 + jiti） | 133.2 MB | 933 ms | 1198 ms |
| **pir（QuickJS 解释器）** | **86.0 MB** | **257 ms** | **414 ms** |
| pir（QuickJS + JIT） | 90.9 MB | 288 ms | 472 ms |

同一插件下 pir 大约轻 35%，启动与每轮耗时都约为 Node 的 1/3——因为它不付 V8 的
堆，也不付 jiti 的编译。JIT 只增加约 5 MB 代码缓存；但在扩展风格代码上它对耗时
是轻微净亏，所以保持 opt-in。

QuickJS 内部，JIT 的代价与收益（同机、单编译 worker、与同 crate 纯解释器对比）：

| 负载 | 解释器 | JIT | |
|---|---|---|---|
| 纯算术循环 | 12.5 ms | 10.0 ms | 1.24x |
| 很长的单循环 | 12.0 ms | 4.9 ms | **2.44x** |
| 扩展风格（驱动循环频繁调短函数） | 97.6 ms | 100.7 ms | ~1.0x |

这个分界就是重点。编译后的代码发起 JS 调用要走通用 CALL 桥——约等于十次解释器
调用的簿记开销——而循环只能拿**未装箱**的工作去摊薄它。扩展模块恰好是对面那种
形状：包装循环每轮都调用短函数。编译它们是亏的，所以这个 fork 拒绝编译任何含
JS 调用的函数，默认也就停在解释器上。

这个 fork 修掉的问题（每条都经实测，见工作区 `Cargo.toml` 的 patch 注释）：

- **析构能 abort 整个进程。** 持锁期间 panic 会毒化锁，而 guard 的 `Drop` 在
  析构里二次 `unwrap` 这个 poison——Rust 里这是非展开路径，于是进程直接 abort
  （`jit` 退出码 101，解释器是 0）。现在锁对 poison 容错，detach 也改为非阻塞。
- **编译器 panic 会烧掉重试预算。** Cranelift panic 是后端 bug，每次attempt 都
  一模一样；现在第一次就终局拉黑，而不是耗满四次。
- **`BaselineOnly` 会编译亏本的函数。** 两个洞：无环无调用的函数被编了却还不起
  原生调用桥（捕获箭头 0.15x、包装函数 0.66x），以及“身体比进出簿记还短”的函数
  因该检查只在 Tier2 扫描里而一直留在原生（`leaf(3)` 这类实测 0.60x）。前者在
  入队前拒绝；后者在实测平均每调用耗时证明开销主导后，退回解释器——复用上游
  已有的 `ENTRY_DOMINATED_BASELINE_NS` 规则，接到 `BaselineOnly` 的维护路径上。

attach 通路本身是新增的：上游的 `Jit::attach` 要同步 `Runtime`，而没有任何公开
API 能拿到 `AsyncRuntime` 持有的那个，所以像这样的宿主根本接不上后端。
`AsyncRuntime::attach_jit_backend` 属于 core fork。

扩展作者无需做任何事：默认跑解释器，发布二进制不启用 `js-jit`。

### AOT 的边界

"提前编译"有两种，但只有一种能移植到插件宿主：

- **把插件源码编译成原生代码**：不行。最接近的真实实现是 Perry
  (`PerryTS/perry`)——SWC → LLVM，产物里没有运行时也没有 JIT，hello world
  约 300 KB——但它的插件模型是另一套生态，不是更快的 pi。Perry 插件是用 Perry
  编译出的 `.dylib`/`.so`，导出 `plugin_activate(api_handle)`；宿主本身必须是
  Perry 程序（插件 dylib 的 `perry-runtime` 符号保持未解析："One GC, one
  arena, one runtime"）。而 pi 插件是 npm 上的 TS 模块，在 JS 对象上调
  `pi.on`/`pi.registerTool`。要对接就得把整个 pi ExtensionAPI 重写成 Perry
  库，并把每个插件重新编译——正好是"零改动 pi 插件"的反面。语言层更早就挡住了
  大多数真实插件：Perry 明确不支持 `eval()`、不支持动态 `require()`/`import()`，
  而 `pi-tool-repair` 依赖 TypeBox，其编译器用 `globalThis.Function(...)` 在
  运行时生成校验器。Perry 对此的官方答案是 `--enable-js-runtime`——把 QuickJS
  再链进来，文档称其"on par with adding a JIT to the binary"，即只要有任意
  代码能在运行时到达，运行时编译器就离不开进程。改用用户机器编译则需要 178 MB
  的编译器 npm 包外加 LLVM/linker（Windows 约 1.5 GB），破坏"无负担安装"。
  "进程内无编译器 / 插件零改动 / 无负担安装"三者必须放弃一个，Perry 不改变这个结构。
- **把 JS 编译成 QuickJS 字节码、在带外完成**：可行。这正是扩展运行时已有的机制，
  现在把时机移到安装时：`pir install` / `pir update` 把包内扩展模块及其相对导入
  编译进字节码缓存，安装后的第一次会话直接加载字节码，不再付 SWC + 引擎编译。
  该过程只编译（`Module::declare` 不执行插件代码）、有预算上限、永不让安装失败；
  `PIR_EXT_WARM=0` 可关闭。

实测（原地测量，不复制目录——在 Windows 上复制会给后测的一侧额外加上首次读盘成本），
40 个模块走 `--help-extensions`：

| 模块大小 | 缓存开（读 blob） | 缓存关（编译） | 效果 |
|---|---:|---:|---|
| ~0.5 KiB | 121 ms | 127 ms | 无差别——低于 1 KiB 门槛 |
| 32 KiB | 109 ms | 194 ms | 快 1.8 倍 |

blob 携带模块记录加调试表，约为源码的 2 倍，所以低于 1 KiB 时多读一次的代价超过
了省下的编译。因此小于 `MIN_CACHE_SOURCE_BYTES` 的源码一律不进缓存；真实插件
（`pi-tool-repair` 的 blob 为 12–81 KB）远在门槛之上。

用 `-e <path>`（文件或目录）加载。发现路径还包括：

- `<agentDir>/extensions`
- `<cwd>/.pi/extensions`（受信任门控）
- 已安装的包（见 [`customization.md`](customization.md#包)）

`--no-extensions` 关闭全部发现；显式 `-e` 仍会加载。`--only-builtin` 是默认发现与
`--no-extensions` 之间的快速路径：只加载 Rust 内置能力（以及显式命名的
`builtin:<name>`），完全不启动 QuickJS。

## 信任边界

扩展不是操作系统沙箱。已加载的 JS/TS 扩展可以使用 Rust 实现的
`node:fs`、`child_process`、可联网模块和 `resources_discover`；这些能力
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

工具参数 schema 在加载时校验。`pi.on(event, handler)` 只拒绝非字符串或空名（加载时
抛 `TypeError`）；不在派发注册表里的名字仍会注册（兼容按更新 SDK 编写的扩展），但只
`console.warn` 一次且永远不会触发。自定义事件用 `pi.events.on`。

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
  `timeout`；**不支持** `opts.signal`——对话框会一直打开到超时，传入时 prelude
  只警告一次）、`notify`、`setTitle`、`setWidget`、`setStatus`、`getEditorText`、
  `setEditorText`、`setFooter`、`setHeader`、`setTheme`、`onTerminalInput`、
  `custom` 覆盖层。
- `ctx.newSession` / `fork` / `navigateTree` / `switchSession` / `reload` /
  `waitForIdle`。
- `ctx.executeTool(name, params, { background: true })` — 嵌套、有深度上限的工具
  调用。带 `background` 时，await 到的是带调用 id 的占位信封，真实结果稍后以
  同一 `toolCallId` 的 `tool_result` 事件到达。
- `ctx.compact(options)`、`ctx.abort()`。
- `ctx.sessionManager` — 标量 getter（`getSessionId`、`getSessionPath`、
  `getCwd`、`getLeafId`、`getHeader`、`getLabel`、`getSessionDir`）很便宜；集合 getter
  （`getEntries`、`getTree`、`getBranch`、`getSessions` 等）会解析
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
见 [`hooks.md`](../hooks.md)。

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
- `pi.registerProvider` 也会注册分类器与图像模型（OpenRouter 的
  chat-completions 图像模型为 `openrouter-chat-images`，其专用的
  `POST /images` 端点模型为 `openrouter-images`；另有
  `typesafe-system-one`、`openai-decisions`、
  `cloudflare-workers-ai-system-one`）；扩展可调用
  `models.generateImages` / `models.classify`。上游 v1.8.0 拆分了两套
  OpenRouter 图像 API，加载旧版本保存的目录时会自动迁移到
  `openrouter-chat-images`。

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
- `PIR_EXT_BYTECODE_CACHE=0` 关闭磁盘转译模块缓存。小于 1 KiB 的源码不进缓存：
  blob 约为源码 2 倍大，微模块重新编译比读回更便宜。
- `PIR_EXT_WARM=0` 关闭安装期预热（`pir install`/`pir update` 在下次启动前
  预编译包内模块）。
- `/reload` 移除旧工具与渲染器后重新执行扩展。

内部实现——原生桥、字节码缓存、模块解析、队列边界——归档在
[`archive/superseded/extensions-internals.md`](../archive/superseded/extensions-internals.md)。

## 另见

- [`customization.md`](customization.md) — 技能、提示词模板、包。
- [`providers.md`](providers.md) — 自定义 provider 与虚拟模型。
- [`builtins.md`](builtins.md) — 原生移植。
- [`sdk.md`](sdk.md) — 在 Rust 中嵌入。
