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

## 运行时内部

上面的章节描述扩展作者看到的契约；这一章描述它背后的机制，面向调试启动慢、处理器卡住、
导入被拒或内存上限的人。代码分在两个 crate：`crates/pir-js-runtime/`（引擎、Node 表面、
shim、字节码缓存、模块解析）与 `crates/pir-core/src/extensions/`（宿主适配层：actor
邮箱、触达 agent 的宿主函数、限额接线）；`pir-core` 重导出运行时的类型，所以
`crate::extensions::…` 仍可解析。

### 原生值桥

跨 Rust↔JS 边界的桥有两座，热的那座不再编码 JSON。`globalThis.__pir_native` 暴露接受并
返回活 QuickJS 值（`Object`/`Array`/原始值）的函数，在进程内把它与 `serde_json::Value`
树互转（`runtime/native_bridge.rs`）。上下文快照、事件派发、工具执行，以及
models/usage/tool/command 快照都以对象过界——接缝处没有 `JSON.stringify`/`JSON.parse`。
较旧的 `__pir_host` 字符串表仍作回退：prelude 调用点用
`typeof __pir_native?.x === "function"` 守卫，所以没有原生层的启动路径会原样退化到字符串
桥。扩展源码不因这一切做任何改动。

递归的 JS→JSON 遍历上限为 4096 层：病态嵌套值会抛出 JS 错误，而不是撑爆原生栈。名为
`__proto__` 的自有键走 `Object.defineProperty`，因为普通 `[[Set]]` 路径会丢弃该值或把
原型重指。

### Rust 实现的 Node 内置

扩展看到的 Node/npm 表面（`node:fs`、`node:crypto`、`child_process`、`zlib`、
`http`/`net`、`worker_threads`、`node:sqlite`、`bcrypt`、`dns`、`path`、`os`、`process`
等）以 Rust 实现在 `crates/pir-js-runtime/src/pir_node/`，基于 `serde_json::Value` 和
单一的 `NodeError` 形状（`{ok:false, code, message, syscall, path, errno}`，含 Node 的
libuv `errno`）。它不依赖 rquickjs；唯一入口 `NodeRuntime::invoke(module, op, &Value)`
分派 `os`、`process`、`path`、`crypto`、`zlib`、`sqlite`、`bcrypt`、`child`、`fs_watch`、
`fs`、`dns`、`npm`、`http`、`worker`。JS 侧通过唯一漏斗
`globalThis.__pirNode.invoke(module, op, payload)` 到达，传的是活值；遗留的
`__pir_host.node`/`nodeExt` 字符串入口只是线格式传输：解析一次 JSON 后调用同一个
`NodeRuntime`，因此两种传输不会分叉。

字节量大的调用绕过通用漏斗：`__pirBufferCodec`、`__pirPath`，以及
`__pirFsRead`/`__pirFsWrite`/`__pirCryptoDigest`/`__pirCryptoHmac`/`__pirCryptoRandom`
内核接受活的 `Uint8Array`/字符串并返回活值，所以多 MB 的读、写或摘要不在任一侧做
base64。每个调用点都保留 `__pirNode.invoke` 或纯 JS 分支作回退；形状被接受后宿主内核失败
会以同样的 `code`/`syscall`/`path`/`errno` 形状重新抛出，而不是回退，因此写了一半的
append 绝不会重放。元数据形状的调用也绕过漏斗：`__pirFsStat`、`__pirFsExists`、
`__pirFsReaddir` 与 `__pirProcessCwd` 直接答 Node 形状（且 `process.cwd()` 在
shim 里备忘、由 `process.chdir` 清除；`chdir` 的宿主 op 更新的是运行时局部 cwd，
不是宿主进程的 cwd）。`__pirUrlParse` 与
`__pirInspect` 沿用同样的形状规则：参数形状不归它管时答 `undefined`，由 shim 跑自己的
Node 精确实现。

`tests/perf_parity.rs` 把 51 个操作的语料分别跑过 `pir js` 和真实 `node`，打印
ns/op 以及在 1x/2x/4x/10x 范围内的占比（需要 `PATH` 上有 Node，故 `#[ignore]`；
`PIR_PERF_THRESHOLD=0.8` 才启用门禁）。剩余的差距是结构性的：`EventEmitter#emit`、
`new URL`、`JSON.stringify`、`querystring.parse` 和 `path.join` 是 V8 内联进调用者的
亚微秒内置，而内嵌引擎要付一次解释器分派加一次 C-ABI 穿越。

### AOT shim 字节码

内嵌 JS shim 离线编译为 QuickJS 模块字节码，运行时不再在启动时解析约 4 MB 的 shim
源码。`cargo run --bin pir-gen-bytecode --features extensions` 写出
`crates/pir-js-runtime/assets/bytecode/`：

- `prelude.js.txt.qc` —— 每个运行时求值的脚本启动 shim（`eval_shim_precompiled`）；
- `node_globals.js.txt.qc` 与 `node_modules_bootstrap.js.txt.qc` —— 两个 Node 兼容启动
  包，用合成名编译，因为它们的文本由许多文件型 shim 拼装；
- `v/*.qc` —— 加载器能解析的每个虚拟模块，按其**规范**名编译。QuickJS 以解析后的名字
  作模块缓存键，字节码内的名字必须与解析器返回的一致；否则每次导入都会造出新实例。

每个 blob 是 52 字节守卫头 ——
`magic("PIRQCJS\0", 8) | format_version=1 (u32 LE) | payload_len (u32 LE) |
flags=0 (u32 LE) | sha256(payload) (32)` —— 后跟引擎字节码。`api::bytecode::payload`
检查 magic、格式版本与长度；`manifest.txt`/`virtual-manifest.txt` 钉住各 payload 摘要
（并对每个 blob 做 `Module::load` 冒烟测试）。过期或引擎升级后的 blob 会回退到
deflate 源码路径，而不是加载。字节码绑定构建所用的 QuickJS 版本与字节序：编辑 shim、
改动 shim 注册表或升级引擎后需重新生成。原始 shim 源码在
`crates/pir-js-runtime/assets/js/*.js.txt`，以 deflate 压缩内嵌
（`scripts/gen_shims_deflate.py`，`--check` 可校验）——blob 必须留在 `src/` 之外，
因为源码卫生门禁会把 `src/` 下每个文件当 UTF-8 文本读。

`PIR_EXT_BYTECODE=0` 强制走源码路径；因为守卫头记录的是 payload 而非源码，编辑
`.js.txt` 却不重新生成会静默继续跑旧 blob。`PIR_EXT_SHIM_SRC=1` 从 checkout 的
`assets/js/` 读 shim 源码而非内嵌 blob（仅开发用：安装或移动过的二进制继续用 blob，
文件缺失也会回退到 blob）。shim 的编辑循环就是
`PIR_EXT_SHIM_SRC=1 PIR_EXT_BYTECODE=0`。

### 磁盘扩展字节码缓存

磁盘上的扩展模块在某个源码修订首次出现时，仍要经 SWC 转译并由 QuickJS 编译。
`bytecode_cache` 把该编译产物持久化并用 `Module::load` 重载，让工作每个源码修订只发生
一次，而不是每次启动、每个 worker 运行时或每次 reload 都发生：

- 键是 `sha256("pir-ext-bytecode-3" NUL 模块名 NUL 原始源码字节)`，在 SWC **之前**计算，
  命中即跳过转译与编译；编辑过的文件必定未命中。转译器对同一输入输出变化时递增
  `CACHE_SCHEMA`；QuickJS 自带字节码版本，因此引擎升级会让 `Module::load` 失败并回退，
  而不是误读旧 blob。
- 文件在 `<agent_dir>/cache/ext-bytecode/<key>.qc`；写入是临时文件 + rename，并发
  `pir` 进程绝不会读到半个 blob。目录每个进程清理一次、之后每 64 次写入清理一次，上限
  1024 个文件 / 64 MiB，按最旧优先删到 768 个文件 / 48 MiB。进程内缓存上限 512 条 /
  32 MiB，读回的 blob 最大 16 MiB。
- 失败总是软性的：`Module::load` 拒绝的 blob 会被驱逐，调用方回退到
  `Module::declare`；只读目录只是意味着“无缓存”。blob 保留调试信息
  （`strip_debug: false`）——没有它 QuickJS 会拒绝从缓存模块做动态 `import()`。
- 小于 `MIN_CACHE_SOURCE_BYTES`（1024）的源码从不缓存：blob 约为源码 2 倍大，多一次
  读文件的代价超过重编译微模块。
- `PIR_EXT_BYTECODE_CACHE=0`（也接受 `false`/`off`）关闭读写；删除该目录总是安全的。
- 安装期预热（`warm.rs`，`PIR_EXT_WARM=0` 关闭）在首次启动前把包内 ESM 模块及其相对
  导入编译进缓存：只编译（`Module::declare` 不执行插件代码），单次最多 512 个文件 /
  32 MiB 原始源码，永不让安装失败。CJS/JSON 互操作包装保留源码路径（它们很小，且只
  引用真实模块）。

### 模块解析与沙箱根

磁盘模块在读之前先做权限检查：

- **规范路径包含。** 每个解析出的文件都做 canonicalize，且必须 `starts_with` 某个已注册
  的规范根，所以符号链接和 `..` 按真实目标判断，而非拼写。
- **入口门控。** `-e <dir>` 注册该目录；`-e <file>` 注册其包入口根。每个发现的入口在
  读源码前重新检查，位于根外时以
  `entry is outside the allowed extension roots or not a real file` 失败。
- **相对、绝对与 `file:` 导入。** 相对导入按导入者的真实目录解析，且必须留在根下；
  `file:` URL 与绝对路径被接受，非本地 file URL 或位于所有根外的路径以
  `outside the allowed extension roots` 拒绝。
- **裸包作用域。** 裸 ESM 导入和 `require` 经 `node_modules`/`package.json` 解析；结果
  文件必须在其包根下，且只有真实安装的包会自动注册包根（`#` 别名或外部链接的目录树不能
  授予新根）。未知 `node:` 内置和原生 `.node` 插件仍被拒绝。
- **标识。** 模块的规范路径编码进合成的 `pir-ext:` 名字（`%`、`?`、`#` 被转义）；
  `?query`/`#fragment` 后缀保留为 id 的一部分，所以 `./x.mjs` 与 `./x.mjs?v=1` 像
  Node 里一样是两个模块。按 id 加载时会重新 canonicalize，真实文件与该 id 不再匹配则拒绝。

### 测量扩展启动

`PI_TIMING=1` 为每个阶段向 stderr 输出一行 `pir-timing: <phase>: <ms>ms`；提示词、载荷
与凭据绝不进日志。阶段包括 `ext.runtime.start`（actor + QuickJS + prelude）、
`ext.runtime.plan_only`（`--only-builtin` 的计划句柄）、`ext.runtime.load`（发现 + SWC
+ 模块求值）、`plugins.host.build`、首次 `ext.event.<name>` 派发、
`ext.handler.<event>`（单次处理器调用，带脱敏身份与 ok/error）、
`ext.host.<module>.<op>`（超过 50 ms 的阻塞桥调用）、`ext.background_job`、
`loadout.first_build`、`prompt.system_prompt_build`、`provider.first_request_send` 与
`provider.first_stream_event`。每个阶段标签每进程至多输出一次（处理器/宿主/后台行例外，
每次发生都输出）；`--only-builtin` 运行只记录 `ext.runtime.plan_only`，绝不出现
`.start`/`.load`。`PI_TIMING=1` 时加载还会输出解析后的限额
（`pir-ext: resolved limits: memory=… stack=… …`）。

### 事件派发预算与 actor 响应性

所有扩展共享一个 QuickJS actor 线程，四条规则阻止一个卡住的处理器拖住宿主：

1. **命令预算。** `callTimeoutMs` 同时作用于调用方运行时和 actor：tokio 等待与 QuickJS
   中断截止时间同时到期，actor 中止 JS 执行。
2. **后台抢占。** 已完成命令遗留的 promise 续体（没有命令在飞）按单次调用预算运行，并在
   宿主命令排队后 100 ms 被中断，所以提示词/工具/UI 操作绝不排在后台工作之后；执行该
   命令前会恢复运行时。
3. **`before_agent_start` 预算。** 使用更短的 `beforeAgentStartTimeoutMs`（默认 10 秒）；
   到期后运行继续并给出警告，回复被丢弃，超时后入队的副作用按派发 epoch 丢弃。
4. **清单发现缓存。** `ManifestCache` 最多保留 128 个解析过的 `package.json`，按实时
   文件的长度+mtime 校验；清单变化会重读，`/reload` 清空缓存。

同一个 QuickJS 中断处理器还读取为 worker 运行时安装的外部中止标志，所以父进程的
`terminate`/`/reload` 能在下一个字节码边界停掉纯同步循环（`while (true) {}`）。剩余的
限制：阻塞超过预算的宿主桥调用（巨大的 `readdir`/`readFile`、不可中断的操作系统调用）
无法被 QuickJS 中断——调用方的截止时间会返回，但 actor 留在该调用里。合法的慢处理器应
提高 `extensionLimits.callTimeoutMs`/`beforeAgentStartTimeoutMs`。

### 堆上限触发时

过量分配的调用以清晰的错误失败，会话和其他扩展保持可用（清除挂起异常、排空任务队列、
跑 GC）：

```
tool `memoryHog` failed: extension exceeded its JS memory limit (512 MB);
raise `extensionLimits.memoryMb` in ~/.pi/agent/settings.json or set
PI_EXT_MEMORY_MB (0 = no limit)
```

接近上限（≥ 80%）时每次越线输出一次警告：

```
pir-ext: JS heap at 430 MB of the 512 MB memory limit (83%); raise `extensionLimits.memoryMb` ...
```

QuickJS 分配器默认是系统分配器；`PIR_QJS_ALLOC=pool` 选用尺寸分级池（64 KiB slab，
小块走各尺寸类空闲链表，大块转发给系统分配器）。每个运行时（含每个 worker 运行时）拥有
独立的池。选了池之后，`PIR_QJS_ALLOC_STATS=1` 会在该运行时而拆除时输出一行
`PIR_QJS_ALLOC stats allocs=… alloc_bytes=… frees=… large=… in_use_bytes=…`。限额解析
顺序：显式注入的 `ExtensionLimits`（SDK/嵌入方）原样胜出，然后 `PI_EXT_*`，然后全局
设置，最后默认值；`/reload` 会重新应用。`PI_EXT_STACK_MB` 超过 16 会钳到 16——
rquickjs 把任何超过其 `MAX_SANE`（16 MiB）的请求读作 `0`，那会静默关掉 QuickJS 的栈
检查而非报错，所以 actor 预留两倍 JS 栈再加 8 MiB 原生余量。

### 队列边界

每条宿主↔JS 队列都有界且边界可见。源头能暂停时，生产者等待（真正的背压：OS 管道/socket
不再被读）；只有 Node 会合并或截断的地方（watcher 通知、阻塞的 `spawnSync`）才丢弃，
每次丢弃都经 `ext_diag!` 计数（由日志路由做重复折叠）。provider 事件流（`pir-ai-types`）
用同一模式（容量 32 + 生产者背压）。

| 队列 | 边界 | 满时 | 观测 |
|---|---|---|---|
| `fs.watch` 事件 | 每 watcher 1024 条 | 丢最旧，继续投递 | 每次 poll 的 `dropped` 计数 + 首次丢弃及每 1024 次 `ext_diag!` |
| `fs.watch` watcher | 每进程 64 个存活 | 新的 `fs.watch` 失败 | — |
| `child_process` 异步 `spawn` 输出 | 每流 8 MiB | reader 停泊；管道填满、子进程阻塞在 write；不丢字节 | 首次停泊及每 4096 次等待 `ext_diag!` |
| `child_process.spawnSync` 输出 | 每流 8 MiB | 继续排空，丢最旧（`truncated: true`） | `truncated` 字段 + `ext_diag!` |
| `worker_threads` 邮箱 | 每方向 8 MiB 消息文本 | 丢最新数据消息；`error`/`exit` 控制记录豁免 | 每次接收信封的 `droppedCount`/`dropped` + `ext_diag!` |
| `worker_threads` 注册表 | 64 个 worker（跨代 128 个 OS 线程存活） | 新 worker 失败 | — |
| `fetch` 响应体 | 8 MiB 窗口 | reader 停泊；TCP 窗口关闭直到排空 | 仅防御性单块溢出才 `truncated` |
| `http.Server` 待处理请求 | 256 个已解析请求（64 连接、1 MiB 请求体窗口、16 MiB 请求体上限） | 连接线程停泊；超过 120 秒截止即关闭 | 首次停泊及每 256 次等待 `ext_diag!` |
| codemode 沙箱事件 | 每次运行 256 条 | 生产者停泊直到 `codemodePoll` 排空；`idle` 合并 | 满队列 30 秒未排空则丢弃并 `ext_diag!` |
| env-daemon 输出 | 4 MiB 未发送批量；控制道按设计无界 | 批量停泊命令 reader | 超过 4096 帧 / 4 MiB 控制量 `ext_diag!` |
| session 客户端更新缓冲 | 1024 条 `service_update` 帧 / 64 MiB | 丢最旧 | `pending_updates_dropped()` + `ext_diag!` |
| steering / follow-up 收件箱 | 按设计无界，在 1024 条消息处观测 | 从不丢弃或阻塞；每回合排空 | 越过水位线 `ext_diag!` |
| `SessionEvent` 桥 | 每会话 64 条排队派发 | 丢最新；派发上限 10 秒 | — |
| `message_update` | 领先 JS 一侧 16 条逐 delta 线字符串（逐 delta 只读派发） | 流循环等待在飞的派发（背压，不丢）；失败的派发记录并跳过 | `ext_diag!` |

### V8 诊断（`node:v8`）

引擎是 QuickJS，所以 `node:v8` 是加载兼容的诊断表面，不是 V8
（`assets/js/v8_shim.js.txt`、`runtime/host_functions/v8_diagnostics.rs`）：

- `getHeapStatistics()` 采样活的 QuickJS 堆。`malloc_size` 同时映射到 `total_heap_size`
  与 `malloced_memory`，`memory_used_size` 到 `used_heap_size`，`malloc_limit` 到
  `heap_size_limit`；配置了上限时 `total_available_size` 为
  `max(0, malloc_limit - malloc_size)`，否则为 `0`。其余字段
  （`total_heap_size_executable`、`total_physical_size`、`peak_malloced_memory`、
  `does_zap_garbage`、`number_of_native_contexts`、`number_of_detached_contexts`、
  `total_global_handles_size`、`used_global_handles_size`、`external_memory`）是文档化的
  零占位，不是测量值。对象恰好携带 Node v24 返回的十四个键；其中没有
  `external_memory_high_water_mark`。
- `setFlagsFromString("--expose-gc")` 只翻转每运行的标志；`gc` 会注入到此后创建的 `vm`
  上下文，主全局与已存在上下文不变，沙箱显式的 `gc` 属性优先。其他标志不生效。
- `GCProfiler.start()`/`.stop()`、`getHeapSnapshot`、`writeHeapSnapshot`、
  `Serializer`/`Deserializer`（及其默认值）、`serialize`/`deserialize`、`queryObjects`、
  `isStringOneByteRepresentation`、`startCpuProfile` 与 `startupSnapshot.*` 抛
  `ERR_NOT_SUPPORTED`。`getHeapSpaceStatistics()` 返回 `[]`，`getHeapCodeStatistics()`
  与 `getCppHeapStatistics()` 返回零填充对象，`setHeapSnapshotNearHeapLimit` 是空操作，
  `promiseHooks` 是惰性形状，`stopCoverage`/`takeCoverage`/`stopCpuProfile` 返回
  `undefined`。
- `cachedDataVersionTag()` 返回稳定的非零 FNV-1a 标签，种子来自运行时身份
  （`pir/quickjs-ng`、平台、架构、Node 基线）；每次 `setFlagsFromString()` 都把参数混入
  标签，因此标志集变化时它也随之变化——正是调用方依赖的性质。它不声称是 V8 代码缓存版本。

### 运行时说明

- `fs.watch` 使用原生 `notify` 后端；回退轮询是自适应的——观察到变化时 200 ms，连续五
  次安静扫描后退避到 2 秒，任何变化即重置。
- 脚本跑在专用 actor 线程；Rust↔JS 往返交错而不死锁。panic 或 `unload` 使已捕获的
  `pi` 句柄失效。
- `/reload` 在移除旧工具/渲染器后重新执行扩展；每一代会释放它的子进程、worker 线程、
  进行中的 fetch、HTTP/TCP/Unix 服务与 socket、`fs.watch` 线程和文件描述符（关闭时与
  `Drop` 时），作用域化使 reload 不会泄漏被丢弃代的资源。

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
| `registerMode` | 添加会话模式，用 `/mode <label>` 进入。定义是数据：`prompt` 是**字符串**而不是函数（见 [`builtins.md`](builtins.md#定义自己的证据模式)） |
| `registerMessageRenderer` / `registerEntryRenderer` / `registerMarkdownTransformer` | 自定义记录渲染 |
| `registerProvider` / `registerVirtualModel` | 添加或路由模型（见 [`providers.md`](providers.md#虚拟模型)） |
| `registerShortcut` | 绑定 TUI 快捷键；键语法与共享 keymap 语法一致（见下文） |
| `registerFlag` | 添加 CLI 参数；由 `pir --help-extensions` 列出，普通 `--help` 不会执行扩展代码 |
| `registerMCPServer` | 添加 MCP 服务 |
| `events.on` / `events.emit` | 仅 JS 运行时的事件总线 |

### 快捷键

`pi.registerShortcut(key, { handler, description })` 贡献一个全局快捷键
（`handler` 必填，`description` 可选）。`key`
接受与 `keybindings.json` 相同的语法——修饰键 `ctrl`/`control`、`alt`/`meta`/`opt`、
`shift`、`super`/`cmd`/`command`/`win`（顺序任意），然后是命名键（`enter`、`esc`、
`tab`、`backtab`、`space`、`backspace`、`delete`、`insert`、`home`、`end`、
`pageUp`/`pgup`、`pageDown`/`pgdn`、方向键）、`f1`–`f12`、单个字符，或字面量
`+`。修饰键与键名不区分大小写；`clear` 与重复修饰键会被警告并跳过该注册。
chord 会被规范化一次（修饰键顺序 `ctrl+alt+shift+super+key`，别名折叠），注册
获得稳定 id `plugin:<owner>:<canonical-key>`（`owner` 是插件路径；JS 注册用扩展
自身的源路径）。

注册规则：

- 属于内置默认值的 chord 是**保留**的：插件注册会被警告并跳过，插件不能从 TUI
  抢走 `ctrl+o` 或 `enter`。
- 两个插件注册同一 chord 会警告；后注册者胜出（上游 `getShortcuts`），被顶替的
  id 不再解析。
- 派发依据是 id 而不是 chord 字符串：按键路由把实时 keymap 解析成 id，再用该 id
  调用所属的原生或 JS 后端。因此用户重绑能移动处理器而不触碰注册。

用户覆盖按普通层级叠加：同一个 id 上用户层高于内置默认，内置默认高于插件
贡献；同一作用域内同一 chord 的冲突由更高层胜出（失败者报告为被遮蔽）。
`settings.json` 的 `keybindings` 中以插件 id 为键的条目可重绑
（`"plugin:<owner>:ctrl+shift+k": "f7"`），显式 `[]` 则禁用它。由于 id 内嵌
规范化后的注册键，插件修改 `key` 会得到新 id。`/reload` 会重新执行扩展，因此注册
被重新收集（带 generation）、重新叠加用户绑定并原子换入实时映射；`/keys` 会以
`plugin` 来源列出插件 id，`/keys check` 报告被遮蔽的绑定。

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

内部实现——原生桥、字节码缓存、模块解析、队列边界——位于
`crates/pir-core/src/extensions/` 与 `crates/pir-js-runtime/`。

## 另见

- [`customization.md`](customization.md) — 技能、提示词模板、包。
- [`providers.md`](providers.md) — 自定义 provider 与虚拟模型。
- [`builtins.md`](builtins.md) — 原生移植。
- [`sdk.md`](sdk.md) — 在 Rust 中嵌入。
