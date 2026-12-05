# Extensions

pir 通过内嵌的 QuickJS 运行时加载 JS/TS extension（rquickjs + swc 转译）——运行时不需要 Node，也不需要
npm。用 `-e <path>` 加载（文件或目录），或从 `<agentDir>/extensions`、
`<cwd>/.pi/extensions`（受 trust 门控）以及已安装的 packages 中发现（[packages.md](packages.md)）。

## 原生值桥（`__pir_native`）

JS extension 与 Rust 宿主之间的热边界是 JSON **形状**的，但不再是 JSON **编码**的：
`globalThis.__pir_native` 暴露的函数接收并返回活动的 QuickJS 值，在进程内与
`serde_json::Value` 树相互转换（`crates/pir-core/crates/pir-core/src/extensions/runtime/native_bridge.rs`）。上下文快照、事件
派发、工具执行，以及 models/usage/tool/command 快照都以对象形式跨越——接缝处没有 `JSON.stringify` /
`JSON.parse`。旧有的 `__pir_host` 字符串函数仍然保留作为回退：每个 prelude 调用点都用
`typeof __pir_native?.x === "function"` 进行守卫，因此没有原生层的启动路径会无缝降级到
字符串桥。所有这一切都不会修改 extension 源文件。

## Rust 中的 Node 内置模块（`crates/pir-core/src/pir_node`）

Extension 所见的 Node/npm 接口面（`node:fs`、`node:crypto`、`child_process`、`zlib`、`http`/`net`、
`worker_threads`、`node:sqlite`、`bcrypt`、`dns`、`path`、`os`、`process`、……）在 Rust 中实现于
`pir-core` 引擎 crate 的 `pir_node` 模块下。它不依赖 rquickjs：其公共入口是
`NodeRuntime::invoke(module, op, &serde_json::Value) -> Result<serde_json::Value, NodeError>`，每个模块
都保持精确的 Node 错误形状（`{ok:false, code, message, syscall, path}` / libuv `errno`）。该模块拥有
完整的实现——宿主中不存在第二张 op 表。`NodeRuntime::invoke` 恰好派发这些
host-op 模块（`crates/pir-core/src/pir_node/mod.rs`）：`os`、`process`、`path`、`crypto`、`zlib`、`sqlite`、`bcrypt`、
`child`、`fs_watch`/`fsWatch`、`fs`、`dns`、`npm`、`http`、`worker`。带类型的 C-ABI 快速路径（`__pirBufferCodec`、
`__pirPath`、`__pirFs*`/`__pirCrypto*` 内核）是进入同一模块的额外入口，而非第二套
实现。

JS 侧通过一个 C-ABI 漏斗访问它：`globalThis.__pirNode.invoke(module, op, payload)` 接收活动的
QuickJS 值（接缝处没有 `JSON.stringify`/`JSON.parse`）并返回活动值。唯一的 shim 辅助函数
`__pirNodeCall` 优先使用该入口。旧的 `__pir_host.node` / `nodeExt` / `http` / `fsWatch` / `worker`
字符串条目仍然存在，因为异步 shim 泵会直接调用它们，但它们仅是 wire 层的：它们只解析一次
JSON payload 并派发到同一个 `NodeRuntime`，因此每个模块只有唯一实现，且
两种传输方式不会分叉。宿主只通过狭窄的 `NodeHooks` 回调提供必须由宿主拥有的东西：
npm 说明符解析 + 源代码转译，以及每个 worker 的 QuickJS 引擎引导
（worker 传输本身在 `pir-node` 中）。`crates/pir-node/tests/` 覆盖错误封装、路径围栏
和派发，`tests/differential_node.rs` 在 `PATH` 上存在真实 `node` 二进制时进行行为对比。

字节密集的调用会跳过通用漏斗。`__pirBufferCodec`（Buffer 数值/编解码内核）、`__pirPath`
（`join`/`resolve`/`normalize`/`relative`），以及 `__pirFsRead` / `__pirFsWrite` / `__pirCryptoDigest` /
`__pirCryptoHmac` / `__pirCryptoRandom` 接收活动的 `Uint8Array`/字符串参数并返回活动值，因此
多 MB 的读取、写入或摘要绝不会在任一段对 payload 做 base64 编码。每个调用点都保留
`__pirNode.invoke` / 纯 JS 分支作为回退；形状被接受后若宿主内核失败，会以相同的
`code`/`syscall`/`path`/`errno` 形状重新抛出，而非回退，因此部分写入的
追加操作绝不会被重放。

元数据形状的调用同样跳过漏斗：`__pirFsStat(path, lstat)` 返回精确的 `Stats` payload
（`isFile`/`isDirectory`/`isSymbolicLink`/`mode`/`size`/`mtimeMs`/`birthtimeMs`），`__pirFsExists(path)` 返回
布尔值，`__pirFsReaddir(path, dirents)` 返回名称数组或原始 dirents，`__pirProcessCwd()`
返回运行时的 cwd 字符串。目录遍历和每次渲染的 `cwd` 读取原本每次调用都要付出一次 payload 构建、
序列化、解析、`serde_json::Value` 树以及第二次序列化的代价。`process.cwd()` 还会在 shim 中
将结果记忆化：该宿主不支持 `process.chdir`，且运行时 cwd 在构造时固定，
因此稳态成本只是一次属性读取。

相同的形状规则也适用于较新的带类型族：`__pirUrlParse`、`__pirInspect`，以及各工作流的
条目在参数形状不属于它们时返回 `undefined`，此时 shim 会运行自己的
实现（Node 精确的错误文本也位于其中）。

热路径计时是一项测试，而非断言：`tests/perf_parity.rs` 运行一个 51 项操作的语料库（URL、querystring、
path、fs、crypto、Buffer、文本编解码、JSON、util、events、zlib、process），同时经过 `pir js` 和真实的
`node`，并打印 ns/op 以及落在 Node 的 1x/2x/4x/10x 范围内的操作占比。该测试被 `#[ignore]`，因为它
需要 `PATH` 上的 Node；用 `-- --ignored --nocapture` 运行。默认仅报告；设置
`PIR_PERF_THRESHOLD=0.8` 可强制执行项目目标，低于该值时失败。Dev/test 构建以 `opt-level = 0`
编译宿主 crate，因此生产数据请使用 `release-fast` 二进制。

在发布路径上测量（`release-fast`，三次运行取最小值，同一主机上的 Node v24.22.1）：51 项操作中有 9 项
至少与 Node 一样快（fs read/exists、zlib deflate/inflate、pbkdf2、randomByte、Buffer.concat、
TextEncoder、sha256-1MB），29% 在 2x 以内，47% 在 4x 以内，75% 在 10x 以内。其余差距是结构性的：
`EventEmitter#emit`、`new URL`、`JSON.stringify`、`querystring.parse` 和 `path.join` 是亚微秒级的
内置函数，V8 会将其内联到调用方，而本运行时则要付出解释器派发加 C-ABI 跨越的代价；
弥补这些差距需要 JIT，而非更多原生代码。语料库中的每条热路径都有原生/C-ABI 或
预编译 bytecode 实现，因此没有任何一条被留作纯 JS 重新实现。

## 预编译 shim bytecode

内嵌的 JS shim 会离线编译为 QuickJS 模块 bytecode，因此运行时实例在启动时不再
解析约 4 MB 的 shim 源码：

- 生成器：`cargo +stable-x86_64-pc-windows-gnu run --features extensions --bin pir-gen-bytecode` 写入
  `crates/pir-core/assets/bytecode/`。
  - `crates/pir-core/assets/bytecode/prelude.js.txt.qc` —— 每个运行时求值的脚本启动 shim（`eval_shim_precompiled`）。
  - `crates/pir-core/assets/bytecode/node_globals.js.txt.qc` 和 `node_modules_bootstrap.js.txt.qc` —— 两个 Node 兼容启动
    包。它们的文本由许多基于文件的 shim 组装而成，因此以合成名称编译，
    而非作为一个 `Shim`。
  - `crates/pir-core/assets/bytecode/v/*.qc` —— 加载器能解析的每个虚拟模块（`@node/*`、typebox、pi packages），
    以其**规范**模块名编译。QuickJS 的模块缓存以该解析后的名称作为键，因此
    bytecode 内部的名称必须与之匹配；否则每次 import 都会创建全新的模块实例
    （`crypto.subtle` 身份检查会捕获这一点）。
- Guard：52 字节的 `magic("PIRQCJS\0", 8) | format_version=1 (u32 LE) | payload_len (u32 LE) | flags=0
  (u32 LE) | sha256(payload) (32)`，后接引擎 bytecode。`api::bytecode::payload` 检查 magic、
  格式版本和 payload 长度（并拒绝空/不匹配的 payload）；摘要由 manifests 固定并由
  接线测试检查。过期或引擎升级后的 blob 会回退到 deflate 源码路径，而非加载。
- Manifests：`crates/pir-core/assets/bytecode/manifest.txt` 和 `virtual-manifest.txt` 固定 payload 摘要，由
  `tests/suites/extensions_wiring.rs` 检查，同时还有针对每个 blob 的 `Module::load` 冒烟测试。
- Bytecode 与构建所用的 QuickJS 版本和字节序绑定。编辑 shim、更改
  `Shim` registry 或升级 rquickjs 后需重新生成。
- `PIR_EXT_BYTECODE=0`（`false`/`off`）使每个 shim 从源码加载而非内嵌 blob。Guard
  头部记录的是 payload 而非源码，因此没有这个开关时，未重新 AOT 的 shim 编辑会静默继续运行
  旧代码——在编辑/测试循环中使用它，发布前重新生成。
- `PIR_EXT_SHIM_SRC=1` 从 `CARGO_MANIFEST_DIR` 记录的 checkout 中的
  `crates/pir-core/crates/pir-core/src/extensions/api/js/<name>` 读取虚拟 shim 的源码（`api::node_shims::dev_shim_source`），
  而非内嵌的 deflate blob。它只是开发覆盖：已安装的二进制、移动过的 checkout 或缺失的文件会静默继续使用
  内嵌源码。只有虚拟模块走这条路径；prelude 和组装好的
  `node_globals`/`node_modules_bootstrap` 包始终读取其内嵌的 `Shim` 源码，因此编辑其中之一
  仍需重新构建。只要 `PIR_EXT_BYTECODE` 启用，AOT blob 仍然优先，因此虚拟 shim
  编辑循环是 `PIR_EXT_SHIM_SRC=1 PIR_EXT_BYTECODE=0`。

## 磁盘 extension bytecode 缓存

磁盘上的 extension 模块（`.ts`/`.js` ESM 入口及其相对导入）在首次看到某个源码修订版时，仍须由 SWC
转译并由 QuickJS 编译。`bytecode_cache` 会持久化该已编译模块，
并在后续运行时用 `Module::load` 加载，因此每个源码修订版只需工作一次，而非每次
`pir` 启动、worker 运行时或 extension reload 都要做一次：

- 键：`sha256("pir-ext-bytecode-3" NUL canonical module name NUL raw source bytes)` —— schema 字符串是
  `CACHE_SCHEMA`（`crates/pir-core/src/extensions/bytecode_cache.rs`），哈希在 SWC **之前**计算，因此命中会同时跳过
  转译和编译。编辑过的文件必然未命中。
- 位置：`<agent_dir>/cache/ext-bytecode/<key>.qc`（`PIR_AGENT_DIR` 可隔离测试/替代安装）。写入
  采用临时文件 + 重命名，因此并发的 `pir` 进程绝不会读到部分 blob；该目录每个进程裁剪一次——
  超过 1024 个文件 / 64 MiB 时，按最旧优先删除至 768 个文件 / 48 MiB。
- 失败总是软性的：被 `Module::load` 拒绝的 blob 会被淘汰，加载器回退到
  `Module::declare`，只读的缓存目录只意味着“无缓存”。QuickJS 会编码自己的 BC 版本，
  因此升级 rquickjs 会回退而非误读旧 blob；当转译器对未变输入的输出发生变化时，
  请提升 `CACHE_SCHEMA`。
- 在 release 构建上按模块测量：73 KiB TS = 5.1 ms 转译 + 2.3 ms QuickJS 编译 → 0.4 ms bytecode
  加载；295 KiB TS = 26 ms + 12 ms → 1.6 ms。端到端经过加载器，一个 95 KiB 模块可节省约 8 ms 启动
  时间（固定的运行时/prelude 启动不受影响）。
- `PIR_EXT_BYTECODE_CACHE=0`（也接受 `false`/`off`）禁用读写；删除该目录总是安全的。
- CJS/JSON 互操作包装器保持源码路径：它们很小，且只引用真实模块，CommonJS
  运行时通过自己的缓存加载该模块。

## 模块解析与沙箱根

磁盘模块在被读取前会进行权限检查（`crates/pir-core/src/extensions/loader.rs`、
`crates/pir-core/crates/pir-core/src/extensions/runtime/runtime.rs`）：

- **规范包含。** 每个解析出的文件都会 `std::fs::canonicalize`，并且必须 `starts_with`
  一个已注册的规范根（`is_within_allowed_roots`、`allowed_module_file`）。因此符号链接和 `..`
  按真实目标判断，而不按字面写法。
- **入口门控。** `-e <dir>` 注册该目录；`-e <file>` 注册其 package 入口根。
  每个发现的入口在其源码被读取或播种前都会再次对照根检查；位于根之外的入口
  会以 `entry is outside the allowed extension roots or not a real file` 失败
  （`ExtensionRuntime::load` / `allowed_entry_path`）。
- **相对、绝对和 `file:` 导入。** 相对导入相对于导入方的真实目录解析，并且必须位于某个根之下。
  `file:` URL 和绝对路径会被接受（`path_specifier_to_local`）；非本地文件 URL
  （`file://host/x`）或位于所有根之外的路径会被拒绝（`outside the allowed extension roots`）。
- **裸包作用域。** 裸 ESM 导入和 `require` 通过 `node_modules`/`package.json` 解析
  （`npm_resolve`）。解析出的文件必须位于其 package 根之下。package 根只会
  为真实的已安装 package 自动注册；`#` 别名或外部链接的树无法授予新的根。
  未知的 `node:` 内置模块仍会被拒绝；解析失败的裸 npm 说明符在加载时失败。
- **身份。** 模块身份是编码进合成 `pir-ext:` 名称的规范路径
  （`module_name_for`）。路径中的 `%`、`?` 和 `#` 会被转义；`?query`/`#fragment` 后缀仍是
  id 的一部分，因此 `./x.mjs` 和 `./x.mjs?v=1` 与 Node 一样是不同模块。加载 id 会重新规范化
  路径，若真实文件不再匹配该 id 则拒绝。

## 原生优先的插件优先级（`PIR_PREFER_NATIVE`）

作为 JS packages 完整原生移植的 builtins 会自动胜出：当 Rust builtin 与 JS
package 同时出现在 `subagent`、`mcp`、`codemode`、`tool-search`、`todo` 或 `context-mode` 的加载计划中时，JS
入口会被丢弃，只运行 Rust 实现。无需修改插件源码、无需标志、也没有解释执行 JS
的开销——这是默认行为，因为原生移植的意义就在于让未修改的插件获得原生
吞吐量。

两条单面规则同样始终开启，因为两份副本会导致重复应用：`builtin:tool-repair`
会抑制 JS 的 `pi-tool-repair`，`builtin:phone` 会抑制 `@malinamnam/pi-phone`。`PIR_PREFER_NATIVE=0`
（也接受 `false`/`off`）会为这六对完整移植恢复上游的 first-wins 行为，供
有意让 JS package 胜出的用户使用。见 `crates/pir-core/src/plugins/loader.rs` 的 `NATIVE_PRECEDENCE`。

## 默认禁用的 packages

`@malinamnam/pi-phone` 保持已安装并出现在 `packages` 中，但**默认被跳过**：它会启动一个本地
Web 服务器，每次启动耗费约 14 MB 的 QuickJS 堆。两种选用方式：

```bash
# Option 1: enable default-disabled packages (GLOBAL settings only —
# a project .pi/settings.json cannot opt in for the user).
#   ~/.pi/agent/settings.json:
#   { "defaultDisabledPackagesEnabled": true }
pir

# Option 2: name the package explicitly; an explicit -e always wins.
pir -e ~/.pi/agent/npm/node_modules/@malinamnam/pi-phone
```

该 package 通过规范化路径和 `package.json` 的 `"name"` 匹配——npm 安装
（`<agentDir>/npm/node_modules/@malinamnam/pi-phone`）、本地 checkout 或符号链接的 node_modules 条目均可。
跳过时，一条 `[ext]` 诊断会指明该选用方式；`--no-extensions` 会丢弃默认发现；显式的 `-e` 仍会加载
该路径。启用后运行的是未修改的 JS package。

## 仅 builtin 模式（`--only-builtin`）

`--only-builtin` 是默认发现与 `--no-extensions` 之间的快速路径：

```bash
pir --only-builtin                 # Rust builtins only
pir --only-builtin -e builtin:phone  # explicit default-off builtin still loads
pir --only-builtin -e ./my-ext.ts  # ignored: one [ext] diagnostic names it
pir --only-builtin --no-extensions # --no-extensions wins (no builtins, no JS)
```

- **计划**：按 CLI 顺序显式指定的 `-e builtin:<name>` 条目（去重），然后是每个默认启用的 builtin——
  即常规计划的 builtin 子集；`phone` 保持默认关闭。
- **忽略**：settings 的 `extensions`、项目/用户自动发现、已安装 `packages` 的 extensions，以及磁盘上的
  `-e` 路径（只报告一次：`[ext] --only-builtin ignores N on-disk extension path(s): …`）。
- **无 JS 运行时**：只有 `builtin:<name>` 伪路径，因此得到仅计划型 `ExtensionHandle`（`has_js_runtime() ==
  false`）——没有 QuickJS actor、prelude、SWC 转译、`node:*` shims 或 npm/config 扫描。
- **原生接口面完整**：每个 builtin 的 tools/commands/hooks 都通过统一的插件宿主注册
  （`subagent`、`mcp`、`codemode`、`context-mode`、`tool_search`、`tool-repair`、`todo`、`memory`，以及
  指定时的 `phone`）。
- **优先级与宿主**：`--no-extensions` 优先（行为不变：只有显式 `-e` 路径，不注入 builtins）；该
  标志是全局的，对于 TUI、RPC、print 和 `--mode json` 只解析一次，而 `server`/`client` 不加载 extension
  运行时（同 `--no-extensions`）。SDK 等价物：`AgentBuilder::only_builtin(true)`（[sdk.md](sdk.md)）。

## 为 extension 启动计时

`PI_TIMING=1` 会为每个阶段向 stderr 输出一行 `pir-timing: <phase>: <ms>ms`；不包含 prompt、payload 或凭证。
阶段：`ext.runtime.start`（actor + QuickJS + prelude）、`ext.runtime.plan_only`（`--only-builtin` 的仅计划句柄）、
`ext.runtime.load`（发现 + SWC + 模块求值）、`plugins.host.build`、首个
`ext.event.<name>` 派发、`ext.handler.<event>`（一次 handler 调用，耗时含 await，脱敏的身份信息，ok/error）、
`ext.host.<module>.<op>`（超过 50 ms 的阻塞桥调用）、`ext.background_job`、
`loadout.first_build`、`prompt.system_prompt_build`、`provider.first_request_send`、`provider.first_stream_event`。
每个阶段标签在每个进程中至多输出一次（按 handler/host/background 的行按发生次数输出）；`--only-builtin`
运行会记录 `ext.runtime.plan_only`，绝不记录 `.start`/`.load`；handler 行带有耗时 ms 以及
`status=ok|error`。

### 事件派发预算与 actor 响应性

一个 extension 与所有其他 extension 共享同一个 QuickJS actor 线程。四条规则防止卡住的 handler
把持宿主：

1. **命令预算。** `callTimeoutMs` 在调用方运行时和 actor 上都强制执行：tokio 等待和
   QuickJS 中断截止时间同时到期；actor 会中止 JS 执行（`event <name> dispatch timed out`）。
2. **后台抢占。** 已完成命令遗留的 promise 续体（没有命令任务在途）在
   每次调用预算下运行，并在宿主命令入队后约 100 ms 被中断，因此 prompt/tool/UI 操作
   绝不会排在后台工作之后；在该命令运行前，运行时会恢复。
3. **`before_agent_start` 预算。** 使用较短的 `beforeAgentStartTimeoutMs`（默认 10 s）；到期时该运行
   会继续执行并给出警告，回复被丢弃，超时后入队的副作用会按
   派发 epoch 丢弃。
4. **Manifest 发现缓存。** `npm_resolve::ManifestCache` 最多保留 128 个已解析的 `package.json` 值，
   以实时文件的 length+mtime 校验；变更的 manifest 会被重读，`/reload` 会清空缓存。

同一个 QuickJS 中断处理器还会查询为 worker 运行时安装的外部中止标志，因此父级的
`terminate`/`/reload` 会在下一个 bytecode 边界停止纯同步循环（`while (true) {}`）。

剩余限制：阻塞时间超过预算的宿主桥调用（巨大的 `readdir`/`readFile`、不可中断的 OS
调用）无法被 QuickJS 中断——调用方的截止时间返回，但 actor 仍停留在该调用中。对合法的
handler，请提高 `extensionLimits.callTimeoutMs` / `beforeAgentStartTimeoutMs`。

## 结构

```ts
export default function (pi) {
  // register a tool
  pi.registerTool({
    name: "roll",
    description: "Roll a die",
    parameters: {
      type: "object",
      properties: { sides: { type: "number", description: "sides" } },
      required: ["sides"],
    },
    async execute(_id, params, signal, onUpdate, ctx) {
      const value = 1 + Math.floor(Math.random() * params.sides);
      return { content: [{ type: "text", text: String(value) }] };
    },
  });

  // register a slash command
  pi.registerCommand("roll", { handler: async (args, ctx) => { /* ... */ } });

  // event hooks
  pi.on("before_provider_request", async (event, ctx) => { /* mutate payload */ });
  pi.on("session_start", async (_event, ctx) => {
    await ctx.ui.notify("hello", "info");
  });
}
```

## `pi` API 接口面

`registerTool`（带 `defaultActive`/`exposure`）、`registerCommand`（带标志的 slash 命令）、
`registerMessageRenderer` / `registerEntryRenderer` / `registerMarkdownTransformer`、`registerProvider` /
`registerVirtualModel`（[custom-provider.md](custom-provider.md)）、`registerShortcut`、`registerFlag`、
`registerMCPServer`、`events.on/emit`。工具参数 schema 在加载时校验；`pi.on(event, handler)` 对
已知事件注册表采取 fail-closed（未知名称会在加载时抛 `TypeError`；可接受集合：
`crates/pir-core/src/plugins/coverage.rs::is_known_event`）。用 `registerFlag` 添加的 CLI 标志会列在
`pir --help-extensions` 中（对应上游的 `Extension CLI Flags:` 帮助小节）；`--help` 本身从不执行
extension 代码。

`pi.events` 是**仅 JS 运行时**的总线：`emit` 会同步调用 prelude 的 `busSubs` 订阅者
（`prelude.js.txt:3075`）。原生 `EventService`（`PluginContext::events()`）是独立的 Rust 总线，两面之间没有
桥接——JS 发出的事件不会到达原生订阅者，反之亦然
（`crates/pir-core/src/agent_session/plugin_services.rs:178-182`、`:4161-4219`；
`crates/pir-core/src/plugins/services/mod.rs:2112-2126`）。

## `ctx` 接口面

- `ctx.model`、`ctx.thinkingLevel`、`ctx.hasUI`、`ctx.isProjectTrusted()`
- `ctx.ui.*`：`select/confirm/input/editor`（带可选请求级 `timeout` 的对话框桥）、`notify`、
  `setTitle`、`setWidget`、`setStatus`、`getEditorText`
- `ctx.newSession / fork / navigateTree / switchSession / reload / waitForIdle`
- `ctx.executeTool(name, params, { background: true })`（嵌套、有深度限制；带 `background` 时，await 到的
  封装是一个带有调用 id 的占位符，真实结果随后以带有相同 `toolCallId` 的 `tool_result` 事件
  到达）
- `ctx.compact(options)`、`ctx.abort()`、`ctx.exec`（宿主支持的 exec，可中止）
- `ctx.sessionManager`：标量 getter（`getSessionId`、`getSessionPath`、`getCwd`、`getLeafId`、`getHeader`、
  `getLabel`）读取专用的宿主字段，只需一次查找；条目/集合 getter（`getEntries`、`getTree`、
  `getBranch`、`getChildren`、`getSessions`、`getEntry`、`getLeafEntry`、`buildContextEntries`、
  `buildSessionProjection`）解析完整快照，按 session 指纹缓存——未变化的 push 不会重建
  任何内容，并跳过插件的 `on_session_context` 扇出。

## V8 诊断（`node:v8`）

引擎是 QuickJS，因此 `node:v8` 是加载兼容的诊断接口面，而非 V8
（`crates/pir-core/crates/pir-core/src/extensions/api/js/v8_shim.js.txt`、`crates/pir-core/crates/pir-core/src/extensions/runtime/host_functions/v8_diagnostics.rs`）：

- `getHeapStatistics()` 采样活动的 QuickJS 堆。`malloc_size` 映射到 `total_heap_size` 和
  `malloced_memory`，`memory_used_size` 映射到 `used_heap_size`，`malloc_limit` 映射到 `heap_size_limit`；
  配置了上限时 `total_available_size` 为 `max(0, malloc_limit - malloc_size)`，否则为 `0`。
  `total_heap_size_executable`、`total_physical_size`、`peak_malloced_memory`、`does_zap_garbage`、
  `number_of_native_contexts`、`number_of_detached_contexts`、`total_global_handles_size`、
  `used_global_handles_size` 和 `external_memory` 是文档化的零值占位符，而非实测值。
  该对象恰好携带 Node v24 返回的十四个键；`external_memory_high_water_mark` 不在
  其中。
- `setFlagsFromString("--expose-gc")` 只翻转每个运行时的标志。此后创建的 vm 上下文中会植入
  `gc`；主全局不变，现有上下文不变，显式的沙箱 `gc`
  属性优先。其他标志无效。
- `GCProfiler.start()` / `.stop()` 抛出 `ERR_NOT_SUPPORTED`。堆快照（`getHeapSnapshot`、
  `writeHeapSnapshot`）、`Serializer`/`Deserializer`（及其默认值）、`serialize`/`deserialize`、
  `queryObjects`、`isStringOneByteRepresentation`、`startCpuProfile` 和 `startupSnapshot.*` 抛出相同的
  代码。`getHeapSpaceStatistics()` 返回 `[]`；`getHeapCodeStatistics()` 和 `getCppHeapStatistics()` 返回
  零填充对象；`setHeapSnapshotNearHeapLimit` 是空操作；`promiseHooks` 是惰性形状；
  `stopCoverage`/`takeCoverage`/`stopCpuProfile` 返回 `undefined`。
- `cachedDataVersionTag()` 返回一个稳定的非零 FNV-1a 标签，种子来自运行时身份
  （`pir/quickjs-ng`、平台、架构、Node 基线）。每次 `setFlagsFromString()` 调用都会把其参数
  折入该标签，因此标志集变化时标签也变化——这正是调用方使用它的目的。它并不
  声称是 V8 code-cache 版本。

## 资源限制

Extensions 共享一个 QuickJS 运行时；pir 对资源设限，使失控的 extension 只让自己的调用失败，而非
拖垮宿主进程。

| 设置（`extensionLimits`） | 环境变量覆盖 | 默认值 | 含义 |
|---|---|---|---|
| `memoryMb` | `PI_EXT_MEMORY_MB` | 128 MiB | 共享运行时的 QuickJS 堆上限；`0` 禁用上限 |
| `stackMb` | `PI_EXT_STACK_MB` | 16 MiB | JS 栈；`0` 保持默认，超过 16 的值截断为 16。Worker 运行时始终请求 `WORKER_JS_STACK_BYTES`（16 MiB）：rquickjs 的 `set_max_stack_size` 会把任何超过 16 MiB 的请求静默读作 `0`，这会禁用栈检查而非报告错误（过去请求 32 MiB 的 worker 会以关闭守卫的状态运行）。降低的值只适用于共享宿主运行时，不适用于 worker |
| `gcThresholdMb` | `PI_EXT_GC_THRESHOLD_MB` | QuickJS 默认值 | GC 阈值 |
| `callTimeoutMs` | `PI_EXT_CALL_TIMEOUT_MS` | 30000 | 事件派发和工具执行的每次调用超时 |
| `hookTimeoutMs` | `PI_EXT_HOOK_TIMEOUT_MS` | 1800000 | 保留前缀 hook 调用的超时（`__pir_stream:` / `__pir_route:`） |
| `beforeAgentStartTimeoutMs` | `PI_EXT_BEFORE_AGENT_START_TIMEOUT_MS` | 10000 | `before_agent_start` 生命周期派发的预算；超时的派发会被放弃，运行继续 |

`0` 会禁用 `memoryMb`/`gcThresholdMb`；对于 `stackMb` 和超时，`0` 保持默认（栈检查必须保持
启用；中断需要正的截止时间）。无效的环境变量值会被忽略并给出诊断。

```json
// ~/.pi/agent/settings.json
{ "extensionLimits": { "memoryMb": 512, "callTimeoutMs": 60000 } }
```

**仅限全局作用域。** 引擎读取 `<agentDir>/settings.json` 以及 `PI_EXT_*`。项目的 `.pi/settings.json`
无论是否受信任，都永远无法放宽这些限制。解析顺序：显式注入的 `ExtensionConfig::limits`
（SDK/嵌入方）原样优先，然后是 `PI_EXT_*`，然后是全局 settings，最后是默认值。限制在
`/reload` 时重新应用（运行时的 `set_call_timeout` 覆盖不具粘性）。

`pir js` 是刻意的例外：它运行在同一个 QuickJS 引擎上，但不继承 extension 的堆
策略。`PIR_JS_MEMORY_MB` 选择启用 MiB 上限；`0`/未设置表示不设上限，格式错误的值会报告
到 stderr 并被忽略。`pir js` 既不读 `PI_EXT_MEMORY_MB` 也不读 `extensionLimits`（见
[environment-variables.md](environment-variables.md)）。

QuickJS 分配器默认是系统分配器。`PIR_QJS_ALLOC=pool`（不区分大小写）选择
64 KiB-slab size-class pool；`system`、未设置及其他任何值保持 `AsyncRuntime::new()`。选择 pool 后，
`PIR_QJS_ALLOC_STATS=1` 启用进程全局计数器，并在该运行时销毁时打印一行
`PIR_QJS_ALLOC stats allocs=… alloc_bytes=… frees=… large=… in_use_bytes=…`；未选择 pool 时该变量
不起作用。每个运行时（包括每个 worker 运行时）都拥有独立的 pool
（`crates/pir-core/crates/pir-core/src/extensions/runtime/qjs_alloc.rs`）。

### 堆上限触发时

过度分配的调用会以清晰的错误失败；session 和其他所有 extension 仍可正常使用（挂起的
异常被清除、作业队列被排空、GC 运行）：

```
tool `memoryHog` failed: extension exceeded its JS memory limit (512 MB);
raise `extensionLimits.memoryMb` in ~/.pi/agent/settings.json or set
PI_EXT_MEMORY_MB (0 = no limit)
```

接近上限（≥ 80%）时每次越过都会记录一条警告——且开启 `PI_TIMING=1` 时，每次 extension 加载
会输出一行报告解析出的限制：

```
pir-ext: JS heap at 430 MB of the 512 MB memory limit (83%); raise `extensionLimits.memoryMb` ...
pir-ext: resolved limits: memory=512 MB stack=16 MB gc_threshold=default call_timeout=30000 ms hook_timeout=1800000 ms
```

Codemode 沙箱保有自己的按脚本上限（`codemode.sandboxMemoryMb`，默认 128 MiB，
`PIR_CODEMODE_MEMORY_MB`，`0` = 不设上限）；见 [codemode.md](codemode.md)。

### 队列上限

每个宿主↔JS 队列都有界，且上限是可见的。**如果源头可以暂停，生产者就等待**（真正的
背压：OS pipe/socket/transport 停止被读取）；只有在 Node 会合并或截断的地方（watcher
通知、阻塞的 `spawnSync`）队列才会丢弃，且每次丢弃都通过 `ext_diag!` 计数（`[ext]
…` / `[env-daemon] …` / `[env-client] …` / `[session] …`，由日志路由器折叠重复）。Provider 事件流
（`crates/pir-ai-types/src/event_stream.rs`，容量 32 + 生产者
背压）使用相同的模式。

| 队列（来源） | 上限 | 满时行为 | 观测方式 |
|---|---|---|---|
| `fs.watch` 事件（`fs_watch_fns.rs`） | 每个 watcher 1024 个事件 | 丢弃最旧，继续投递 | 每个 `watchPoll` 的 `dropped`（累计）+ 首次丢弃及每 1024 次时的 `ext_diag!` |
| `child_process` stdout/stderr，异步 `spawn`（`child_fns.rs`） | 每流 8 MiB | 读取方暂停：pipe 填满，子进程阻塞在 `write`；不丢字节 | 首次暂停及每 4096 次等待时的 `ext_diag!`；`truncated` 为 false |
| `child_process.spawnSync` stdout/stderr | 每流 8 MiB | 继续排空，丢弃最旧字节（`truncated: true`） | `truncated` 字段 + 首次丢弃及每 4096 个块的 `ext_diag!` |
| `worker_threads` 邮箱（`worker_fns.rs`） | 每个方向 8 MiB 消息文本 | 丢弃最新数据消息；`error`/`exit` 控制记录豁免 | 每个接收封装中的 `droppedCount`/`dropped` + `ext_diag!` |
| `fetch` 响应体（`http_fns.rs`） | 8 MiB 窗口 | 体读取方暂停（TCP 窗口关闭）；`fetchPoll` 排空并唤醒它 | 仅在防御性的单块溢出时 `truncated`，转为响亮的流错误；取消会释放暂停的读取方 |
| `http.Server` 待处理请求（`http_fns.rs`） | 256 个已解析请求 | 连接线程在可见前暂停；超过 120 s 截止时间后连接关闭 | 首次暂停及每 256 次等待时的 `ext_diag!` |
| `http.Server` 流式请求体（`http_fns.rs`） | 每请求 1 MiB 窗口 | 连接线程在 `serverBody` 排空期间暂停；到期会使读取失败并关闭 | 到期时的 `ext_diag!` |
| codemode 沙箱事件（`plugins/codemode.rs`） | 每次运行 256 个事件 | 生产者暂停直到 `codemodePoll` 排空；`idle` 被合并，`started`/`done` 绕过 | 满队列 30 s 内未排空时 `ext_diag!`（丢弃一个事件，计数） |
| env-daemon 输出（`env_daemon/output.rs`） | bulk：4 MiB 未发送；control：按设计无界 | bulk 会暂停命令读取方；control 是优先通道（ping、cancel 结果） | 超过 4096 帧 / 4 MiB control 时，以及首次 bulk 暂停 + 每 1024 次时的 `ext_diag!` |
| env-client 发件箱（`env_client/connection.rs`） | 无界，在 4096 帧时观测 | 从不暂停或丢弃：`write` 在调用方任务中运行，每一帧都等待回复 | 水位、首次越线及每 1024 次时的 `ext_diag!` |
| session client 更新缓冲（`client/mod.rs`） | 1024 个 `service_update` 帧 | 丢弃最旧（订阅更新是最新状态信号） | `pending_updates_dropped()` + 首次丢弃及每 1024 次时的 `ext_diag!` |
| steering / follow-up 收件箱（`agent_session/inbox.rs`） | 按设计无界，在 1024 条消息时观测 | 从不丢弃或阻塞；每轮次排空 | 超过水位时的 `ext_diag!` |

## 运行时说明

- `fs.watch` 使用原生 `notify` 后端（`extensions` 启用 `dep:notify`）；回退轮询是自适应的——
  观测到变化时 200 ms，五次静默扫描后回退到 2 s，任何变化都会重置。
- 相对、绝对和 `file:` 导入在允许的根下的磁盘上解析；已知的 `node:*` 内置模块
  由 shim 表提供，裸 npm packages 通过 `node_modules`/`package.json` 解析。未知的
  `node:` 内置模块和原生 `.node` addons 会被拒绝。
- 脚本运行在专用的 actor 线程上；Rust↔JS 往返可交错进行而不会死锁。panic 或 `unload`
  会使已捕获的 `pi` 句柄失效。
- `/reload` 在移除旧 tools/renderers 后重新执行 extensions；每一代都会释放其子进程、
  worker 线程、进行中的 fetch、HTTP/TCP/Unix server 和 socket、`fs.watch` 线程和 fs
  描述符（在关闭时和从 `Drop` 中），作用域经过限定，因此 reload 不会泄漏被丢弃那代的资源。
