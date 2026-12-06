# 针对 pir Node 面的 Node.js 测试套件审计

一次审计：`pir js` 运行时能执行 Node 自带测试套件的多少内容，需要哪些 shim，以及当时记录的结论。

日期：2026-11-20
审计者：research agent（工作树按只读处理；本次审计只写了本文件）
受测运行时：`C:\wp\empty\_pir_node_wt\target\debug\pir.exe`（`pir js`，声称 `v24.19.0`）
参考运行时：`C:\wp\empty\tools\node-v24.22.1-win-x64\node.exe`（v24.22.1）
语料库：nodejs/node 标签 `v24.22.1`，稀疏克隆位于 `C:\wp\empty\_scratch\node-suite-probe\node`

> **历史快照。** 第 6.1-6.3 节以及阻塞项/层级计数是对更早的
> 12:08/13:06/13:08/15:08 各二进制文件的测量。第 6.4 节是 15:08 debug 二进制的最终固定运行
> （`sha256 ed86f4…`）。Shim 源码和 AOT blob 后来重新生成（20:36-22:36），因此当前
> 工作树可能比这些记录的结论更新；以下注释标出了已知会
> 产生影响的地方。数字按记录保留，未作改写。

## 结论

**部分可用，且显然值得做。** 该套件是一个可用的完整性/正确性工具，适用于 pir Node 面中公开的、进程内的部分，但不适用于整个套件。

- `test/parallel/*.js` 的 99.9% 都 require `test/common`，而 Node 真正的 `test/common/index.js` 经一个 **3 行 shim**（`process.config.variables` 默认值）后可在 pir 下加载。在默认路径上它不需要 `internalBinding`、`primordials` 或 `process.binding`。
- 加上该 shim 以及 `NODE_TEST_KNOWN_GLOBALS=0`，一个精选的 58 个纯 API 测试样本在 Node 上**100% 有效（58/58 通过）**，在 pir 上得到 **25 通过、12 断言失败、14 其他错误、6 不支持、1 超时**。57/58（98%）产生了有意义的结论。
- 一个 438 测试的“纯公开 API、无 flag、无 child/worker/internal”子集得到 **174 通过（39.7%）、241 失败、7 显式不支持、6 跳过、10 超时**；**422/438（96.3%）产生了有意义的结论**。数字在两个进行中的构建间保持稳定（175 vs 174 通过）。
- 对全部 `test/parallel` 随机抽取的 298 个文件样本（含 http/net/crypto/worker/CLI）得到 **41 通过（13.8%）、80 跳过（26.8%）、23 断言、92 错误、29 不支持、33 超时**。较低的比率反映的是超出范围的协议/原生/harness 特性，而非纯 API 层。
- 对全部 4,183 个 `test/parallel/*.js` 的启发式划分：**Tier A 5（0.1%）、Tier B 2,640（63.1%）、Tier C 1,027（24.5%）、Tier D 511（12.2%）**。此外，456 个 `.mjs` 测试在审计时被 ESM 解析器边界阻塞；现已发布的 harness 会在复制的工作根中放置一个 `test/package.json` 边界（`tools/node-suite/runner.py::prepare_work_root`），这解决了父级相对导入的情形，会把其中大多数移入 Tier B/C。

实际目标：**4,183 个 parallel 测试中约 2,300-2,600 个（55-62%）在带有 vendored `common` shim 时可运行**，每一次失败都是对一个面缺口的真实测量。不要期待一个干净的“Node 100% 通过”数字；把该套件当作带有基线 allowlist 的覆盖率/缺口账本使用。

## 1. 方法与注意事项

实际运行的命令（下文所有数字都来自这些形态）：

```sh
git clone --depth 1 --filter=blob:none --sparse --branch v24.22.1 \
  https://github.com/nodejs/node C:/wp/empty/_scratch/node-suite-probe/node
git -C C:/wp/empty/_scratch/node-suite-probe/node sparse-checkout set test tools/doc

# one test, from the prepared test root:
PIR_EXT_BYTECODE=0 PIR_AGENT_DIR=<scratch>/agent NODE_TEST_KNOWN_GLOBALS=0 \
  TEST_THREAD_ID=0 timeout -k 2 6 \
  C:/wp/empty/_pir_node_wt/target/debug/pir.exe js parallel/<test>.js

# reference validation of the same copy:
node parallel/<test>.js
```

注意事项：

- 审计期间 pir 二进制一直在重建（mtime 12:08，随后 13:06，再 13:08；在测量运行之后又变为 13:14）。精选的 58 个和 438 子集是在 13:06/13:08 构建上重跑的；298 文件样本来自 12:08 构建。438 的结果有一个测试的变动（175 -> 174 通过），所以数字是稳定的，但任何 harness 都必须按运行记录二进制 mtime/哈希。
- 套件是 v24.22.1；pir 报告 `v24.19.0`。受版本门控的测试可能会有合理差异。
- 仅 Windows 10 x64。Node 的 runner 通常从仓库根运行；原型从一个复制的 `test` 形状根（`work/`）运行，带 `parallel/`、`common/`、`fixtures/`。只有 3 个测试引用字面量 `test/fixtures`；43 个使用 `process.cwd()`，所以这是次要差异。
- `pir js` 接受一个文件和参数，但**不接受 Node CLI flag**。任何带有非平凡 `// Flags:` 头的测试都无法直接运行（Tier C），除非该 flag 可忽略（`--no-warnings`、`--pending-deprecation`）。
- 没有运行 `cargo`。debug 二进制为 328 MB，启动比 release 构建慢。

## 2. 套件布局与典型测试所需

| 路径 | 大小 | 角色 |
|---|---|---|
| `test/parallel/` | 4,641 个文件（4,183 `.js`、456 `.mjs`、24 MB） | 主进程内套件；并行安全 |
| `test/sequential/` | 112 `.js` + 9 `.mjs` | 子进程/CLI/顺序测试；大多为 Tier C/D |
| `test/pummel/` | 64 `.js` | 压力/长时运行；6x 超时 |
| `test/internet/` | 38 `.js` | 需要真实网络；超出范围 |
| `test/fixtures/` | 51 MB，290 个条目 | 测试数据；`common/fixtures` 解析 `../fixtures` |
| `test/common/` | 50 个模块，389 KB | Harness：断言、tmpdir、fixtures、spawn 辅助函数、inspector 辅助函数 |
| `test/common/index.js` | 1,103 行 | 每个测试都要加载的守门者 |
| `test/testpy/`（+ `tools/test.py`，1,867 行） | Python runner | 解析 `// Flags:`/`// Env:`、状态文件、分片、超时 |
| `test/*.status`、`parallel/parallel.status` | 状态文件 | 跳过/flaky 列表；例如 shadow-realm 测试为 SKIP |

一个典型的 parallel 测试：

```js
'use strict';
const common = require('../common');        // 4,178 / 4,183 .js files
const assert = require('assert');
const fixtures = require('../common/fixtures'); // 720 tests
const tmpdir = require('../common/tmpdir');     // 478 tests
tmpdir.refresh();
fs.readFile(fixtures.path('x.txt'), common.mustCall(...));
```

需求，按频率排序（对 `test/parallel/*.js` 的文本出现计数）：

- `common.mustCall` 9,927 次引用，`mustNotCall` 1,653，`skip` 1,397，`hasCrypto` 894，`mustSucceed` 685，`mustCallAtLeast` 394，`expectsError` 225，`platformTimeout` 144，`spawnPromisified` 102，`expectWarning` 70。
- `// Flags:` 头出现在 653 个文件中（15.6%）：`--expose-internals` 365，`--no-warnings` 78，`--expose-gc` 65，`--permission` 46，`--allow-fs-read=*` 45，`--experimental-stream-iter` 44，`--experimental-vm-modules` 26。
- `node:test`（`describe/it/test`）出现在 185 个文件中（4.4%）。
- `worker_threads` 出现在 343 个中，`child_process` 587 个，`process.execPath` 475 个。
- `require('internal/...')` 出现在 365 个中；454 个 `.mjs` 测试导入 `../common/index.mjs`。

`test/common/index.js` 的顶层依赖：`assert`、`fs`、`net`、`path`、`util`（`inspect`、`getCallSites`）、`worker_threads.isMainThread`、`buffer.atob/btoa`、`./tmpdir`、`process.config.variables`、`process.umask`，以及 `net.getDefaultAutoSelectFamilyAttemptTimeout`。`os`、`child_process`、`async_hooks` 和 `internal/test/binding` 是惰性 require 或位于 `NODE_TEST_WITH_ASYNC_HOOKS` 之后。**默认路径上不依赖 `internalBinding`、`primordials` 或 `process.binding`。**

Python runner 以 `TEST_SERIAL_ID`、`TEST_THREAD_ID`、`TEST_PARALLEL` 和 `NODE_SKIP_FLAG_CHECK` 调用 `node <flags> test/<section>/<file>.js`；默认超时为 120 s（debug/ARM 会缩放；pummel 为 6x）。它使用 `.status` 文件处理跳过/flake，并仅在测试使用 `node:test` 时打印/解析 TAP。

## 3. 阻塞项计数（在克隆上验证）

所有计数针对 `test/parallel`，除特别说明外为不互斥：

| 阻塞项 | 文件数 | 备注 |
|---|---|---|
| `require('../common')` | 4,178 / 4,183 `.js` | 5 个例外：3 个按原样通过，2 个失败 |
| `require('internal/...')` | 365 | 对接面测量属 Tier D |
| `--expose-internals` flag | 382 | 与 internal 重叠 |
| `node:test`（`describe/it/test`） | 185 | 审计时属 Tier C（15:08 二进制的 shim 桩抛出“no test-runner host”）；当前 shim 是真正的进程内 runner |
| `worker_threads` | 343 | 在 worker 完整之前属 Tier C |
| `child_process` / `process.execPath` | 587 / 475 | Tier C：自启动与 node 不兼容 |
| `// Flags:` 头 | 653（15.6%） | `pir js` 没有 flag 解析器 |
| 测试名 `*inspector*` | 82 | Tier D（inspector 禁用） |
| 测试名 `test-v8-*` | 23 | Tier D（V8 内部/JIT） |
| addon/napi/wasi/sea 名称 | 4/2/21 | Tier D（原生/超出范围） |
| `.mjs` 文件 | 456 | ESM 可用；审计时父级相对导入失败（见下）。当前 harness 会放置 `test/package.json` 边界 |

## 4. 层级（对 4,183 个 `.js` 的首匹配划分）

| 层级 | 数量 | % | 定义 |
|---|---:|---:|---|
| A | 5 | 0.1% | 在原始 `pir js` 下无 shim 即可运行：那 5 个不 require `../common` 的测试。3 个通过（`test-global-console-exists`、`test-regression-object-prototype`、`test-zlib-no-stream`），2 个在审计时失败（`test-sqlite-config`：审计二进制没有 sqlite —— `node:sqlite` 现在是真正的 `DatabaseSync` shim；`test-vm-not-strict`：sloppy 模式语义）。 |
| B | 2,640 | 63.1% | 只需 vendored `common` shim（3 行配置补丁 + `NODE_TEST_KNOWN_GLOBALS=0`）。其中 2,339 个只使用 `common/index`、`fixtures`、`tmpdir`、`countdown`、`arraystream`；301 个还 require `common/crypto`（154）、`common/repl`（39）、`common/debugger`（23）、`common/dns`（16）等。 |
| C | 1,027 | 24.5% | 需要缺失的 harness/运行时特性：`node:test` 159、worker_threads 286、child_process/execPath 468、非平凡 flag 114（类别重叠）。 |
| D | 511 | 12.2% | 不适用于本面：internal/`--expose-internals` 382、inspector 81、addon/平台（napi/wasi/sea）25、`test-v8-*` 23。 |

这些是审计时的类别求和，并非互斥划分。当前的 `tools/node-suite/tiers.py`
互斥规则会产生不同的 B/C/D 总数（`tools/node-suite/README.md` 记录了当前划分）。

此外，**456 个 `.mjs`** 在 `.js` 划分之外：ESM 本身可用（`import`/`export`、从同级导入 `common/index.mjs` 正常），但审计时从 `parallel/` 执行 `import '../common/index.mjs'` 会失败，报 `Error loading module ...: module source not found`（一个 3 文件探针：父级导入失败，同目录导入成功）。这是模块边界问题，而非 ESM 限制；当前 harness 会放置 `<work>/test/package.json`，使复制的树成为入口包（`tools/node-suite/runner.py:228-237`），从而把这些导入移回被授予的根内。

“Tier B”意味着**可运行**，而非**通过**。大多数 Tier B 失败正是测量信号（缺失 API、校验、错误码）。经验上，438 个纯 API Tier B 测试为 40% 通过 / 55% 失败 / 5% 其他。

## 5. `common` shim

**不要**重新实现 Node 的 common：vendor `test/common`（Node 为 MIT），并修改 `common/index.js` 的第一块：

```js
'use strict';
const process = globalThis.process;
// pir: Node always exposes process.config.variables.
if (!process.config) process.config = {};
if (!process.config.variables) process.config.variables = {};
if (!process.config.target_defaults) process.config.target_defaults = {};
```

在审计时，这就是让 `common/index.js` 加载所需的唯一改动（现在它是一个无害的兼容默认值；桩会发布 `process.config`）。`process.umask(0o022)`、`buffer.atob/btoa`、`util.getCallSites`、`worker_threads.isMainThread`、`net.getDefaultAutoSelectFamilyAttemptTimeout`、`tmpdir` 和 `fixtures` 都能工作。

强制环境：**`NODE_TEST_KNOWN_GLOBALS=0`**。pir 会把约 150 个 `__pir*`/宿主全局泄漏到 `globalThis` 上。启用默认检查时，`common` 的退出处理器会在 `mustCall` 核算运行*之前*因泄漏抛错，从而静默地把缺失调用失败变成退出码 0。已验证：一个从不调用 `common.mustCall` 包装器的测试，无该环境变量时退出 0，有它时退出 1。

其他值得有意设置的 shim/运行时值：

- 审计时（`process.versions` 是 15:08 二进制的 `{ node: '24.19.0' }`）`openssl`/`sqlite` 缺失，所以 `common.hasCrypto` 为 false，**298 个**样本测试中有 **58 个**跳过，报 `1..0 # Skipped: missing crypto`。当前桩（`crates/pir-core/src/extensions/api/js/process_global_stub.js.txt:137-151`）报告 `openssl`、`sqlite`、`uv`、`zlib` 等，因此重建后的二进制不再因该原因跳过；记录的运行仍显示其一次 missing-crypto 跳过。
- `process.config.variables.v8_enable_i18n_support` 在当前桩中仍为 `0`（除 segmenter/format 填充外无 locale 数据），所以 `hasIntl` 为 false，Intl 测试会如实跳过；`node_shared`/`asan` 为假值。同样的权衡。
- `process.execPath` 指向 `pir.exe`，其中 `<exe> file.js` 启动 agent，而非 `pir js file.js`。475 个测试引用 `process.execPath`，许多会自我重新启动；那些会挂起或失败。在存在 node 风格启动器之前属 Tier C（或由 harness 替换一个包装器并把那记录为偏差）。
- 当测试文件本身被传给 `pir js` 时，`process.argv[1]`/`require.main` 是正确的；不要使用 boot/require 包装器（它会破坏 `getCallSites`/`__filename` 测试）。
- `tmpdir` 可用：它使用 `TEST_SERIAL_ID`/`TEST_THREAD_ID` 和 `NODE_TEST_DIR`；给每个 parallel worker 一个不同的 id/dir。
- 除 NODE_TEST_KNOWN_GLOBALS 外，重要的导出（附出现次数）：`mustCall`（9,927）、`mustNotCall`（1,653）、`skip`（1,397）、`hasCrypto`（894）、`mustSucceed`（685）、`mustCallAtLeast`（394）、`isWindows`（295）、`expectsError`（225）、`skipIfInspectorDisabled`（188）、`platformTimeout`（144）、`printSkipMessage`（143）、`mustNotMutateObjectDeep`（120）、`spawnPromisified`（102）、`invalidArgTypeHelper`（100）、`expectWarning`（70）、`PIPE`（68）、`hasIntl`（56）、`getArrayBufferViews`（21）、`canCreateSymLink`（14）、`runWithInvalidFD`（13）、`allowGlobals`（13）、`pwdCommand`（10）、`childShouldThrowAndAbort`（10）、`isAlive`（6）、`nodeProcessAborted`（5）、`getBufferSources`（5）。

建议：发布 vendored common 加一个小的 `overlay/` 补丁，而非重新实现 30 个函数。`mustCall` 的真实语义（退出时核算、`mustNotCall`、警告捕获）很微妙，正是它们让测试有意义。

## 6. 原型结果

### 6.1 精选的 58 测试 API 样本（当前构建，13:08）

选取：来自 `test/parallel` 的匹配 `test-(fs|path|util|events|assert|querystring|url|buffer|string-decoder|stream|zlib)-*` 的小文件，无 worker/inspector/internal/child-process，大多无 flag。每个文件被复制到带 `common/` 和 `fixtures/` 的 `test` 形状工作根，然后直接运行。

Node v24.22.1 在相同的 58 个文件上：**58 通过，0 失败**。

| 结果 | 数量 | 占比 | 含义 |
|---|---:|---:|---|
| PASS | 25 | 43.1% | 行为与 Node 一致 |
| ASSERT | 12 | 20.7% | 值/身份/校验错误 |
| ERROR | 14 | 24.1% | TypeError/RangeError、缺失方法、内部模块缺失 |
| UNSUPPORTED | 6 | 10.3% | `node:test`、`vm.SourceTextModule` |
| TIMEOUT | 1 | 1.7% | `url.parse` 测试重新启动 `process.execPath` |
| **有意义的结论** | **57** | **98.3%** | 除自启动超时外的全部 |

每测试墙钟中位数：**129 ms**；全部 58 个（含那一个 30 s 超时）总计 40 s（不含它约 10 s）。这是 Windows 上的 debug 构建启动。

438 测试子集中按模块族的通过/失败（不是 58；见 6.3）：fs 48/164、stream 69/145、zlib 20/48、buffer 22/47、path 6/11、util 5/8、events 1/5、assert 1/4、querystring 2/2、string_decoder 1/2、url 0/2。querystring 和 path 最强；url、events、assert、fs 最弱。

### 6.2 全部 `test/parallel` 的随机 298 文件样本（构建 12:08）

每第 14 个文件，6 s 超时。含 http/net/crypto/worker/CLI 测试并忽略 flag 头，因此这是对“整套件有用性”的下界，而非对 API 覆盖率的。

| 结果 | 数量 | 占比 |
|---|---:|---:|
| PASS | 41 | 13.8% |
| SKIP | 80 | 26.8% |
| ASSERT | 23 | 7.7% |
| ERROR | 92 | 30.9% |
| UNSUPPORTED | 29 | 9.7% |
| TIMEOUT | 33 | 11.1% |

80 个跳过中，**58 个是 `missing crypto`**，完全由 `process.versions.openssl` 缺失引起；12 个是（如实的）`V8 inspector is disabled`。超时的测试主要由自启动的 child-process 测试构成。

### 6.3 纯 API 子集，438 个测试（当前构建）

选取：匹配 11 个公开 API 前缀的 717 个文件，减去 internal/`--expose-internals`、`node:test`、worker_threads、child_process/execPath、cluster/dgram/net/http/tls/http2、inspector、addon 和非平凡 flag。这是对“带 common shim 的公开 JS API 覆盖率”最干净的估计。

| 结果 | 数量 | 占比 |
|---|---:|---:|
| PASS | 174 | 39.7% |
| ASSERT | 70 | 16.0% |
| ERROR | 171 | 39.0% |
| UNSUPPORTED | 7 | 1.6% |
| SKIP | 6 | 1.4% |
| TIMEOUT | 10 | 2.3% |
| **有意义的结论** | **422** | **96.3%** |

失败分类（258 个非通过、非跳过结果）：断言/行为不匹配 99，缺失校验或拒绝 54，事件/警告从未投递（`mustCall`）47，缺失 API 方法 39，范围/限制语义 10，显式不支持 7，编码语义 2。

### 6.4 在 2026-11-20 15:08:39 +08 / ed86f49a3386 上重跑

运行时间：2026-11-20 17:23 +08。运行时：`C:\wp\empty\_pir_node_wt\target\debug\pir.exe`，大小 328,803,840 字节，mtime `2026-11-20T15:08:39.512208+08:00`，sha256 `ed86f49a3386c63557a9d7cea65f899d993b06e2874526f400568284dde360ee`，报告 `v24.19.0`。语料库：nodejs/node `v24.22.1`（`ce7aaf1cee78b8cf0ce17364260535c418d3ed26`）。Harness：`tools/node-suite/runner.py` + `tools/node-suite/baseline/tier-b-api.txt`（438 个测试），每测试 8 s 超时，5 个 job，每测试一个进程，每测试 `TEST_SERIAL_ID`/`NODE_TEST_DIR`/`PIR_AGENT_DIR`。原始运行：`C:\wp\empty\_scratch\ns-agent\runs\20261120-cabi-aot-final3`；基线：`tools/node-suite/baseline/known-failures.json`。

#### 为什么这些数字使用内嵌 shim 而非源码 shim

指示的探针环境是 `PIR_EXT_BYTECODE=0 PIR_EXT_SHIM_SRC=1`。本次审计期间，另一个进程在持续编辑 `crates/pir-core/src/extensions/api/js/*.txt`（16:36 到 17:02 间最新 mtime 每 10-20 s 变化一次）。因此源码 shim 运行并未描述单一快照：同一二进制在运行间产生不同结论，且有一次运行在 `fs_shim.js` 编辑中途（`fs.realpathSync` not a function）导致全部 438 个测试在启动时失败。harness 现在会在每次运行前后对 shim 树做哈希，若发生变化则记录 `stable: false`。

因此下面的主要数字使用二进制的**内嵌字节码 shim**（`PIR_EXT_SHIM_SRC=0 PIR_EXT_BYTECODE=1`），它们固定到所记录的二进制。它们在六次运行间保持稳定：178 / 176 / 178 / 178 / 177 / 178 PASS；除三个 `fs.watch` 测试外其余一切相同（见稳定性）。在该树安静后用源码 shim 重跑；harness 会记录树哈希，数字将附着于它。

#### 总体计数

| 结果 | 数量 | 占比 | 含义 |
|---|---:|---:|---|
| PASS | 178 | 40.6% | 行为与 Node 一致 |
| ASSERT | 112 | 25.6% | 值、身份错误，或缺失预期抛错 |
| ERROR | 124 | 28.3% | TypeError/RangeError、缺失方法、未处理的拒绝 |
| UNSUPPORTED | 8 | 1.8% | `... is not supported by the pir extension runtime` |
| TIMEOUT | 10 | 2.3% | 8 s 内未完成；进程树被杀 |
| SKIP | 6 | 1.4% | 平台跳过（5）或 missing crypto（1） |
| **有意义的结论** | **422** | **96.3%** | PASS + ASSERT + ERROR + UNSUPPORTED |

254 个非通过结果为 112 个断言、124 个错误、8 个显式不支持的 API 和 10 个挂起。早先 13:06/13:08 二进制的审计记录为 174 PASS / 70 ASSERT / 171 ERROR / 7 UNSUPPORTED / 6 SKIP / 10 TIMEOUT；在重新分类和二进制变化后 PASS 增加 4，而 ASSERT/ERROR 的拆分变动是因为 harness 现在在输出任意位置查找 `AssertionError`，而非仅首个匹配行。旧 PASS 集合是新集合的严格子集：旧构建上通过的测试没有在新构建上失败的。

#### 按模块结果

| 模块 | 总数 | PASS | ASSERT | ERROR | UNSUP | TIMEOUT | SKIP | 通过率 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| fs | 164 | 50 | 47 | 50 | 6 | 6 | 5 | 30.5% |
| stream | 145 | 69 | 23 | 48 | 2 | 3 | 0 | 47.6% |
| zlib | 48 | 20 | 12 | 15 | 0 | 0 | 1 | 41.7% |
| buffer | 47 | 23 | 19 | 5 | 0 | 0 | 0 | 48.9% |
| path | 11 | 6 | 5 | 0 | 0 | 0 | 0 | 54.5% |
| util | 8 | 4 | 2 | 1 | 0 | 1 | 0 | 50.0% |
| events | 5 | 2 | 0 | 3 | 0 | 0 | 0 | 40.0% |
| assert | 4 | 1 | 1 | 2 | 0 | 0 | 0 | 25.0% |
| querystring | 2 | 2 | 0 | 0 | 0 | 0 | 0 | 100.0% |
| string_decoder | 2 | 1 | 1 | 0 | 0 | 0 | 0 | 50.0% |
| url | 2 | 0 | 2 | 0 | 0 | 0 | 0 | 0.0% |

`querystring` 是唯一完全通过的族。`fs` 是最弱的大族（50/164，30.5%），其次是 `zlib`（41.7%）、`stream`（47.6%）和 `buffer`（48.9%）。`url` 在校验上为 0/2，并缺失 `revokeObjectURL`。

#### 开销与稳定性

六次运行的每测试墙钟：中位数 46 ms，p90 109 ms，p99 9.1 s，最大 10.4 s。最终运行：中位数 47 ms，p90 125 ms；438 个测试在 5 路并发下花费 155.0 s 的进程时间总和和 33.8 s 墙钟，含那 10 个八秒超时。debug 构建启动主导了中位数。

六次内嵌 shim 运行中有四次产生 178 PASS；另外两次为 176 和 177 PASS，完全由下面 flaky 的 `fs.watch` 测试解释。唯一的逐测试翻转是 `test-fs-watch-recursive-add-file.js`、`test-fs-watch-recursive-add-file-to-existing-subfolder.js` 和 `test-fs-watch-recursive-add-file-to-new-folder.js`；每个在 6 次运行中通过 5 次，失败一次并报文件系统通知错误。其余 435 个测试在全部六次运行中稳定。

#### 失败 Top-15

以下集群互斥，覆盖 254 个失败中的 217 个。“数量”是该集群中的测试数；代表性测试是运行中的第一个。

| # | 数量 | 归因 | 代表性测试 | 主要 shim |
|---:|---:|---|---|---|
| 1 | 33 | fs 值/语义不匹配 | `test-fs-append-file-sync.js` | `fs_shim.js` |
| 2 | 33 | stream 值/语义不匹配 | `test-stream-catch-rejections.js` | `stream_shim.js` |
| 3 | 30 | fs 参数/类型校验缺失 | `test-fs-append-file.js` | `fs_shim.js` |
| 4 | 20 | fs promise/FileHandle 行为 | `test-fs-promises-appendfile.js` | `fs_promises_shim.js` |
| 5 | 17 | buffer 值/编码不匹配 | `test-buffer-arraybuffer.js` | `buffer_global.js` |
| 6 | 16 | stream 回调/事件从未投递 | `test-stream-duplex-end.js` | `stream_shim.js` |
| 7 | 14 | stream 缺失辅助函数/API | `test-stream-filter.js` | `stream_shim.js` |
| 8 | 10 | zlib 缺失方法 | `test-zlib-brotli-flush.js` | `zlib_shim.js` |
| 9 | 9 | zlib 校验/错误语义 | `test-zlib-brotli-dictionary.js` | `zlib_shim.js` |
| 10 | 7 | zlib 值/语义不匹配 | `test-zlib-brotli-16GB.js` | `zlib_shim.js` |
| 11 | 6 | fs API 显式不支持 | `test-fs-chown-negative-one.js` | `fs_shim.js` |
| 12 | 6 | fs watch/read-stream 挂起 | `test-fs-read-stream-fd-leak.js` | `fs_shim.js` |
| 13 | 6 | fs stream 构造器未用 `new` | `test-fs-stream-construct-compat-error-read.js` | `fs_shim.js` |
| 14 | 5 | fs Windows 符号链接权限 | `test-fs-lchown-negative-one.js` | `fs_shim.js` |
| 15 | 5 | path 导出身份/语义 | `test-path-dirname.js` | `path_shim.js` |

其余 37 个失败是更小的集群：buffer 校验/大小限制（4）、stream 导出身份（4）、stream 构造器/属性行为（4）、assert CallTracker（3）、buffer 弃用警告（3）、events EventTarget/AbortSignal（3）、fs 回调投递（3）、stream 迭代器/pipeline 挂起（3）、util inspect/parseEnv/getCallSites（4）、stream 显式不支持的 API（2）、url 校验/缺失 API（2）、string_decoder fuzz（1）、zlib 回调投递（1）。

#### 代表性失败归因（72 个用例）

选取：全部 8 个不支持测试、全部 10 个超时，以及每个模块/签名族的代表（每个主要模块至少 7 个）。完整日志在运行目录中。“首个错误”已规范化（运行路径到 `<out>`/`<testtmp>`，长数字到 `<n>`），此处截断。

| 测试 | 结果 | Shim | 归因 | 首个错误 |
|---|---|---|---|---|
| `test-fs-chown-negative-one.js` | UNSUPPORTED | `fs_shim.js` | 显式不支持 | Error: test/parallel/test-fs-chown-negative-one.js: fs.chown is not supported by the pir ext... |
| `test-fs-fchown-negative-one.js` | UNSUPPORTED | `fs_shim.js` | 显式不支持 | Error: test/parallel/test-fs-fchown-negative-one.js: fs.fchown is not supported by the pir e... |
| `test-fs-link.js` | UNSUPPORTED | `fs_shim.js` | 显式不支持 | Error: test/parallel/test-fs-link.js: fs.link is not supported by the pir extension runtime |
| `test-fs-statfs.js` | UNSUPPORTED | `fs_shim.js` | 显式不支持 | Error: test/parallel/test-fs-statfs.js: fs.statfs is not supported by the pir extension runtime |
| `test-fs-readfile.js` | UNSUPPORTED | `fs_shim.js` | 显式不支持 | Error: test/parallel/test-fs-readfile.js: fs.statfsSync is not supported by the pir extensio... |
| `test-fs-fchown.js` | UNSUPPORTED | `fs_shim.js` | 显式不支持 | test/parallel/test-fs-fchown.js: Expected values to be strictly deep-equal: |
| `test-stream-compose.js` | UNSUPPORTED | `stream_shim.js` | 显式不支持 | Error: test/parallel/test-stream-compose.js: stream.compose is not supported by the pir exte... |
| `test-stream-duplexpair.js` | UNSUPPORTED | `stream_shim.js` | 显式不支持 | Error: test/parallel/test-stream-duplexpair.js: stream.duplexPair is not supported by the pi... |
| `test-fs-read-stream-fd-leak.js` | TIMEOUT | `fs_shim.js` | 挂起 / 未完成 | testing for leaks from fs.createReadStream().close()... |
| `test-fs-watch-close-when-destroyed.js` | TIMEOUT | `fs_shim.js` | 挂起 / 未完成 | exit code 1 with no output |
| `test-fs-watch-encoding.js` | TIMEOUT | `fs_shim.js` | 挂起 / 未完成 | exit code 1 with no output |
| `test-fs-watch-recursive-add-file-with-url.js` | TIMEOUT | `fs_shim.js` | 挂起 / 未完成 | exit code 1 with no output |
| `test-fs-watch-recursive-promise.js` | TIMEOUT | `fs_shim.js` | 挂起 / 未完成 | exit code 1 with no output |
| `test-fs-watch-ref-unref.js` | TIMEOUT | `fs_shim.js` | 挂起 / 未完成 | exit code 1 with no output |
| `test-stream-drop-take.js` | TIMEOUT | `stream_shim.js` | 挂起 / 未完成 | exit code 1 with no output |
| `test-stream-pipe-manual-resume.js` | TIMEOUT | `stream_shim.js` | 挂起 / 未完成 | exit code 1 with no output |
| `test-stream-readable-infinite-read.js` | TIMEOUT | `stream_shim.js` | 挂起 / 未完成 | exit code 1 with no output |
| `test-util-inspect-long-running.js` | TIMEOUT | `util_shim.js` | 挂起 / 未完成 | exit code 1 with no output |
| `test-fs-append-file.js` | ASSERT | `fs_shim.js` | 缺失校验/抛错 | test/parallel/test-fs-append-file.js: Missing expected exception. |
| `test-fs-assert-encoding-error.js` | ASSERT | `fs_shim.js` | 缺失校验/抛错 | test/parallel/test-fs-assert-encoding-error.js: Missing expected exception (TypeError). |
| `test-fs-append-file-sync.js` | ASSERT | `fs_shim.js` | 值/语义不匹配 | test/parallel/test-fs-append-file-sync.js: Expected values to be strictly deep-equal: |
| `test-fs-open-mode-mask.js` | ASSERT | `fs_shim.js` | 值/语义不匹配 | test/parallel/test-fs-open-mode-mask.js: Expected values to be strictly equal: |
| `test-fs-promises-file-handle-read.js` | ERROR | `fs_promises_shim.js` | 缺失 API 方法 | Unhandled promise rejection: not a function |
| `test-fs-promises-appendfile.js` | ERROR | `fs_promises_shim.js` | 异步拒绝路径 | Unhandled promise rejection: Missing expected rejection (AbortError). |
| `test-fs-promises-readfile-with-fd.js` | ERROR | `fs_promises_shim.js` | 值/语义不匹配 | Unhandled promise rejection: Expected values to be strictly equal: |
| `test-fs-stream-construct-compat-error-read.js` | ERROR | `fs_shim.js` | 构造器未用 new 调用 | TypeError: test/parallel/test-fs-stream-construct-compat-error-read.js: class constructors m... |
| `test-fs-write-stream.js` | ERROR | `fs_shim.js` | 构造器未用 new 调用 | TypeError: test/parallel/test-fs-write-stream.js: class constructors must be invoked with 'new' |
| `test-fs-lchown-negative-one.js` | ERROR | `fs_shim.js` | Windows 符号链接权限 | Error: test/parallel/test-fs-lchown-negative-one.js: EPERM: operation not permitted, symlink... |
| `test-fs-symlink.js` | ERROR | `fs_shim.js` | fs.symlink 中的路径参数校验 | TypeError: test/parallel/test-fs-symlink.js: The "path" argument must be of type string. Rec... |
| `test-fs-read-stream-double-close.js` | ERROR | `fs_shim.js` | 回调/事件从未投递 | Mismatched noop function calls. Expected exactly 1, actual 0. |
| `test-fs-empty-readStream.js` | ERROR | `fs_shim.js` | 缺失 API 方法 | Unhandled promise rejection: not a function |
| `test-fs-promises-exists.js` | ASSERT | `fs_promises_shim.js` | 导出身份/形状 | test/parallel/test-fs-promises-exists.js: Expected "actual" to be reference-equal to "expect... |
| `test-stream-filter.js` | ERROR | `stream_shim.js` | 缺失 API 方法 | TypeError: test/parallel/test-stream-filter.js: not a function |
| `test-stream-map.js` | ERROR | `stream_shim.js` | 缺失 API 方法 | TypeError: test/parallel/test-stream-map.js: not a function |
| `test-stream-once-readable-pipe.js` | ERROR | `stream_shim.js` | 回调/事件从未投递 | Mismatched <anonymous> function calls. Expected exactly 1, actual 0. |
| `test-stream-err-multiple-callback-construction.js` | ERROR | `stream_shim.js` | 回调/事件从未投递 | Mismatched noop function calls. Expected exactly 1, actual 0. |
| `test-stream-aliases-legacy.js` | ASSERT | `stream_shim.js` | 值/语义不匹配 | test/parallel/test-stream-aliases-legacy.js: Expected values to be strictly equal: |
| `test-stream-end-of-streams.js` | ASSERT | `stream_shim.js` | 值/语义不匹配 | test/parallel/test-stream-end-of-streams.js: Expected values to be strictly deep-equal: |
| `test-stream-duplex-destroy.js` | ERROR | `stream_shim.js` | 属性/访问器形状 | TypeError: test/parallel/test-stream-duplex-destroy.js: no setter for property |
| `test-stream-pipe-cleanup.js` | ERROR | `stream_shim.js` | 构造器未用 new 调用 | TypeError: test/parallel/test-stream-pipe-cleanup.js: class constructors must be invoked wit... |
| `test-stream-consumers.js` | ERROR | `stream_consumers_shim.js` | 值/语义不匹配 | Unhandled promise rejection: Expected values to be strictly deep-equal: |
| `test-stream-readable-to-web-byob.js` | ASSERT | `web_streams.js` | 值/语义不匹配 | test/parallel/test-stream-readable-to-web-byob.js: Expected values to be strictly deep-equal: |
| `test-stream-readable-strategy-option.js` | ERROR | `web_streams.js` | 缺失 web-streams 全局 | ReferenceError: test/parallel/test-stream-readable-strategy-option.js: ByteLengthQueuingStra... |
| `test-stream-catch-rejections.js` | ERROR | `stream_shim.js` | 异步拒绝路径 | Unhandled promise rejection: kaboom |
| `test-buffer-arraybuffer.js` | ASSERT | `buffer_global.js` | 值/语义不匹配 | test/parallel/test-buffer-arraybuffer.js: Expected values to be strictly deep-equal: |
| `test-buffer-ascii.js` | ASSERT | `buffer_global.js` | 值/语义不匹配 | test/parallel/test-buffer-ascii.js: Expected values to be strictly equal: |
| `test-buffer-readdouble.js` | ASSERT | `buffer_global.js` | 值/语义不匹配 | test/parallel/test-buffer-readdouble.js: Expected values to be strictly deep-equal: |
| `test-buffer-writeint.js` | ASSERT | `buffer_global.js` | 值/语义不匹配 | test/parallel/test-buffer-writeint.js: Expected values to be strictly deep-equal: |
| `test-buffer-constants.js` | ASSERT | `buffer_global.js` | 缺失校验/抛错 | test/parallel/test-buffer-constants.js: Missing expected exception. |
| `test-buffer-constructor-deprecation-error.js` | ERROR | `buffer_global.js` | 回调/事件从未投递 | Mismatched <anonymous> function calls. Expected exactly 1, actual 0. |
| `test-buffer-tostring-range.js` | ERROR | `buffer_global.js` | 编码路径 | TypeError: test/parallel/test-buffer-tostring-range.js: Unknown encoding: ascii |
| `test-zlib-dictionary.js` | ERROR | `zlib_shim.js` | 缺失 API 方法 | TypeError: test/parallel/test-zlib-dictionary.js: not a function |
| `test-zlib-deflate-raw-inherits.js` | ERROR | `zlib_shim.js` | 缺失 API 方法 | TypeError: test/parallel/test-zlib-deflate-raw-inherits.js: not a function |
| `test-zlib-brotli.js` | ASSERT | `zlib_shim.js` | 缺失校验/抛错 | test/parallel/test-zlib-brotli.js: Missing expected exception (RangeError). |
| `test-zlib-brotli-dictionary.js` | ASSERT | `zlib_shim.js` | 缺失校验/抛错 | test/parallel/test-zlib-brotli-dictionary.js: Missing expected exception. |
| `test-zlib-invalid-input.js` | ASSERT | `zlib_shim.js` | 值/语义不匹配 | test/parallel/test-zlib-invalid-input.js: Expected values to be strictly deep-equal: |
| `test-zlib-failed-init.js` | ASSERT | `zlib_shim.js` | 值/语义不匹配 | test/parallel/test-zlib-failed-init.js: Expected values to be strictly deep-equal: |
| `test-zlib-from-gzip-with-trailing-garbage.js` | ERROR | `zlib_shim.js` | codec/输入校验 | Error: test/parallel/test-zlib-from-gzip-with-trailing-garbage.js: invalid gzip header |
| `test-zlib-brotli-16GB.js` | ERROR | `zlib_shim.js` | 其他行为不匹配 | TypeError: test/parallel/test-zlib-brotli-16GB.js: cannot read property 'buffer' of undefined |
| `test-path-dirname.js` | ASSERT | `path_shim.js` | 值/语义不匹配 | test/parallel/test-path-dirname.js: Expected values to be strictly equal: |
| `test-path-posix-exists.js` | ASSERT | `path_shim.js` | 导出身份/形状 | test/parallel/test-path-posix-exists.js: Expected "actual" to be reference-equal to "expected": |
| `test-path-win32-exists.js` | ASSERT | `path_shim.js` | 导出身份/形状 | test/parallel/test-path-win32-exists.js: Expected "actual" to be reference-equal to "expected": |
| `test-path-win32-normalize-device-names.js` | ASSERT | `path_shim.js` | 其他行为不匹配 | AssertionError [ERR_ASSERTION]: path.win32.normalize("COM9.") === ".\\COM9.", but got "COM9." |
| `test-events-getmaxlisteners.js` | ERROR | `events_shim.js` | 其他行为不匹配 | TypeError: test/parallel/test-events-getmaxlisteners.js: The "emitter" argument must be an i... |
| `test-events-once.js` | ERROR | `events_shim.js` | 异步拒绝路径 | Unhandled promise rejection: The operation was aborted |
| `test-util-parse-env.js` | ASSERT | `util_shim.js` | 值/语义不匹配 | test/parallel/test-util-parse-env.js: Expected values to be strictly deep-equal: |
| `test-util-getcallsites-preparestacktrace.js` | ERROR | `util_shim.js` | 值/语义不匹配 | test/parallel/test-util-getcallsites-preparestacktrace.js: Expected values to be strictly eq... |
| `test-util-exception-with-host-port.js` | ASSERT | `util_shim.js` | 值/语义不匹配 | test/parallel/test-util-exception-with-host-port.js: Expected values to be strictly equal: |
| `test-url-invalid-file-url-path-input.js` | ASSERT | `url_shim.js` | 缺失校验/抛错 | test/parallel/test-url-invalid-file-url-path-input.js: Missing expected exception. |
| `test-url-revokeobjecturl.js` | ASSERT | `url_shim.js` | 值/语义不匹配 | test/parallel/test-url-revokeobjecturl.js: Expected values to be strictly deep-equal: |
| `test-assert-calltracker-calls.js` | ASSERT | `assert_shim.js` | 值/语义不匹配 | test/parallel/test-assert-calltracker-calls.js: Expected values to be strictly deep-equal: |
| `test-string-decoder-fuzz.js` | ASSERT | `string_decoder_shim.js` | 其他行为不匹配 | AssertionError [ERR_ASSERTION]: Mismatch: |

#### 失败说明了什么

- **fs 参数校验是单个最大且可操作的缺口。** 30 个测试失败，因为一个坏参数根本不抛错或抛了错误的错误：无 fd 的 `fs.write`、非数字的 offset/length、坏的编码、`fs.close/fsync/chmod/fchmod/readlink/rename/rmdir/truncate/unlink` 类型检查、`fs.readFile` 编码校验、stream 构造器中的 `options.fs.open` 校验。测试断言 `code`、`name`，有时还断言消息。
- **FileHandle/promises 在审计时大多未实现。** 20 个失败：`FileHandle.read/write/appendFile/chmod/truncate/sync/dispose/stream`、`fs.promises` 身份，以及 abort-signal 拒绝路径（`AbortError` 从未产生）。当前的 `FileHandle` 类实现了 `read/write/readv/writev/readFile/writeFile/appendFile/chmod/chown/utimes/truncate/sync/datasync/stat/close/createReadStream/createWriteStream/asyncDispose`（`crates/pir-core/src/extensions/api/js/fs_shim.js.txt:1672-1930`），且 fs/promises shim 会填充活动对象；针对剩余的 abort/语义缺口重跑。
- **Streams 缺少辅助层和可靠的回调投递。** 14 个测试调用 `Readable.from(...).map/filter/flatMap/forEach/reduce/toArray`、`stream.compose`/`duplexPair`（显式不支持）以及 `pipeline` 重载。另有 16 个以 `Mismatched ... function calls` 结束，因为 `close`/`error`/`end` 监听器或回调从未触发。导出身份（`require('stream')` 形状、旧版别名）又占 4 个。
- **Buffer 的数值/编码语义错误，而非缺失。** 19 个断言比较 `read*`/`write*` 结果、ASCII/UTF-8 检测、通用方法行为和 `toString` 限制。`Buffer` 也不发出 `common.mustCall` 期望的构造器/弃用警告（3 个测试），且 `toString('ascii')` 在某个内部路径上可能报告 `Unknown encoding: ascii`。
- **zlib 在本次运行中缺失方法的面最大。** `params`、`flush`、`_processChunk`、zstd/brotli 辅助函数和若干 stream 方法缺失（10），参数校验不完整（9），codec 行为不同（7：无效 gzip 头、16 GB 路径、初始化失败）。当前 shim 实现了 `params`、`_processChunk` 以及 zstd/brotli 族（`crates/pir-core/src/extensions/api/js/zlib_shim.js.txt:223-400,550-710,770-790`）；针对校验/codec 缺口重跑。
- **Windows 符号链接测试失败既有环境原因也有 harness 原因。** 无开发者模式时 `fs.symlink` 调用返回 `EPERM`，而 `common.canCreateSymLink` 未能检测并跳过；5 个测试因此损失。把这当作 `common`/`fs` 兼容性问题，而非核心 fs bug。
- **十个挂起是真实的。** 五个 `fs.watch*` 测试、`fs.createReadStream().close()` 的 FD 核算、三个 stream 迭代器/pipeline 测试（`drop/take`、`pipe` 手动 resume、无限读取），以及 `util.inspect` 对长时运行结构的检查，都在 8 s 内未完成。它们不是自启动测试。
- **不支持的 API 是显式且易于枚举的。** 八个中有六个是 fs-shim 缺口，覆盖五个不同的 API（`fs.chown`、`fs.fchown`、`fs.link`、`fs.statfs`、`fs.statfsSync`），外加 `stream.compose` 和 `stream.duplexPair`。`test-fs-fchown.js` 仍会到达断言，因为它在不支持调用之后期望不同的失败形状。
- **本次运行中 path 子路径身份是坏的；win32 规范化可能仍存在。** `require('path/posix') !== require('path').posix`，win32 同理；`path.win32.normalize('COM9.')` 返回 `COM9.` 而非 `.\COM9.`；`path.dirname`/`relative` 边界情况不同。当前启动会用活动对象填充 posix/win32 缓存条目（`crates/pir-core/src/extensions/api/node_shims.rs:474-490`），所以预计只剩 normalize/dirname/relative 缺口。

#### 本次运行的已知偏差

- 套件是 v24.22.1；二进制报告 v24.19.0。受版本门控的行为可能会合理不同。
- `NODE_TEST_KNOWN_GLOBALS=0` 是强制的：pir 泄漏宿主/`__pir*` 全局，启用检查时 `common` 的退出处理器会在 `mustCall` 核算之前运行，把缺失调用变成假 PASS。泄漏本身仍是缺陷；该 flag 将其隐藏。
- 438 子集无 flag。`pir js` 没有 flag 解析器；带有不可忽略 `// Flags:` 头的测试属 Tier C，不在此数字中。
- `process.execPath` 与 node 不兼容（`pir.exe file.js` 启动 agent），因此自启动测试被排除在此子集之外。10 个超时是 watch/stream/util 挂起，不是自启动。
- 在本次记录的运行中 `process.versions` 为 `{ node: '24.19.0' }`，所以 `common.hasCrypto` 为 false，一个测试作为“missing crypto”跳过；当前桩会填充完整版本表（`openssl`、`sqlite`、…）。其他五个跳过是平台特定的（lchmod、mkdir mode、readdir buffer/ucs2、递归 watcher）。
- 工作根是仓库形状的（`<work>/test/{parallel,common,fixtures}`），所以 `../../test/common/...` 和 `test/fixtures` 可解析。只有 Node 自己的 `test/` 相对路径有效；npm/CLI/权限模型测试仍超出范围。
- 超时为 8 s，而非 Node 的 120 s。每个超时都确认为挂起，而非缓慢成功。在 Windows 上用 `taskkill /F /T` 杀死整个进程树。
- 源码 shim 模式不是一致的快照（实时编辑）。harness 在 `summary.json` 中记录 `shims.before/after.sha256` 和 `stable`；使用内嵌模式获得固定到二进制的数字，或在树安静后再比较源码 shim 运行。

## 7. 套件立即暴露的 Top 缺口

按广度/影响排序，每个都在原型中观察到：

1. **审计时 `process.config.variables` 缺失。** Node 的 `test/common` 没有它会在加载时崩溃。当前桩会发布 `process.config.variables` 和 `target_defaults`（`crates/pir-core/src/extensions/api/js/process_global_stub.js.txt:170-219`），所以 overlay 补丁现在只是旧二进制的兼容默认值。在把它当作实际阻塞项之前先重跑。
2. **审计时 ESM 父级相对导入失败。** 从 `parallel/` 执行 `import '../common/index.mjs'` -> `module source not found`；同级导入可用。这影响所有导入 common 的 456 个 `.mjs` 测试。当前 harness 会放置 `<work>/test/package.json` 边界（`tools/node-suite/runner.py::prepare_work_root`），所以在把它当作实际阻塞项之前先重跑。
3. **审计时内建扩展子路径身份错误。** `require('path/posix') !== require('path').posix`，`path/win32` 同理；`require('fs/promises') !== require('fs').promises` 且带有一个多余的 own `default`；`require('stream')` 形状不同且缺少 `_stream_readable`/`_stream_writable` 别名。当前启动会用活动对象填充 path 和 fs/promises 缓存条目（`crates/pir-core/src/extensions/api/node_shims.rs:474-490`；`crates/pir-core/src/extensions/api/js/fs_promises_shim.js.txt:40-46`）；在把它当作实际问题之前应先重新检查 stream 别名。
4. **审计时 `node:test` 是一个抛错桩**（`node:test.test is not supported ... no test-runner host`）；185 个 parallel 测试使用它。当前的 `crates/pir-core/src/extensions/api/js/test_shim.js.txt` 是一个真正的进程内 `test/describe/it` runner，带钩子、`t.plan`、子测试、mock 和 TAP 输出。快照断言和 `mock.module` 仍抛 `ERR_NOT_SUPPORTED`，且没有 `--test` 文件发现 CLI；在把它算作 4.4% 阻塞项之前先重跑语料库。
5. **参数校验和错误码不完整。** 54 个测试失败，因为坏输入根本不抛错/拒绝：`new Buffer(42, 'utf8')`、无 fd 的 `fs.write`、带坏/`buffer` 编码的 `fs.readFile`、`fs.close/fsync/chmod` 类型检查、`url.pathToFileURL` 无效路径、Brotli 无效参数、`url.URL` 无效输入。测试断言 `code`、`name`，有时还有精确消息。
6. **缺失方法。** 39 个测试失败并报“not a function”：`FileHandle` 方法（`read`、`write`、`readv`、`writev`、`appendFile`、`chmod`、`truncate`、`sync`、`stream`、`dispose`）、stream 辅助函数（`map`、`filter`、`flatMap`、`forEach`、`reduce`、`toArray`、若干 `pipeline` 重载）、zlib 内部（`_processChunk`、`params`、`flush`、zstd）、`assert.CallTracker#report`、`url.revokeObjectURL`。所记录的二进制也缺少 `stream.compose`/`duplexPair`（八个 UNSUPPORTED 结果中的两个）。工作树源码现在实现了 `compose`、`duplexPair`、有序/无序操作符辅助函数、`CallTracker` 移植、`revokeObjectURL` 参数校验、`FileHandle` 族以及 zlib 的 `params`/`_processChunk`/zstd-brotli（`crates/pir-core/src/extensions/api/js/stream_shim.js.txt:2264,2762,3027,3200`；`crates/pir-core/src/extensions/api/js/assert_shim.js.txt:2885-3056`；`crates/pir-core/src/extensions/api/js/url_shim.js.txt:1088-1094`；`crates/pir-core/src/extensions/api/js/fs_shim.js.txt:1672-1930`；`crates/pir-core/src/extensions/api/js/zlib_shim.js.txt:223-400,550-790`），所以在把这些算作缺失之前先重跑。
7. **本次运行中事件/警告未触发。** 47 个测试以 `Mismatched ... function calls` 结束，因为监听器或警告从未到达：来自 Buffer/`url.parse` 的弃用警告未发出；`EventTarget` 上的 `setMaxListeners`/`getMaxListeners` 是无操作（10 而非 101）；可读流的 `error`/`end` 顺序不同。所记录的 `listenerCount(type, onceWrapper)` 失败现在通过匹配包装器的 `.listener` 处理（`crates/pir-core/src/extensions/api/js/events_shim.js.txt:429-441`）。
8. **审计时 `process.versions` 几乎为空**（仅 `{ node }`），这使 `common.hasCrypto` 为 false，58/298 个样本测试作为“missing crypto”跳过；sqlite、uv、zlib、napi/modules 字段也缺失。当前桩会填充这些字段（`process_global_stub.js.txt:137-151`）；`hasIntl` 保持 false，因为 ICU locale 数据确实缺失，而非字段缺失。
9. **全局面污染与 `process.execPath`。** 约 150 个 `__pir*`/宿主全局泄漏到 `globalThis`，使 common 的泄漏检查失效（因此需要 `NODE_TEST_KNOWN_GLOBALS=0`），且 `process.execPath` 无法以 node 风格运行文件（`pir.exe file.js` 启动 agent；只有 `pir js file.js` 有效）。475 个测试会自我重新启动；33/298 个样本测试因此超时。
10. **编码/限制与 `vm` 语义。** `StringDecoder` 在 `ascii` 下错误处理高位字节；`Buffer#toString` 不会强制转换非字符串编码对象，并在该路径上报告 `Unknown encoding: ascii`；`MAX_STRING_LENGTH` 与 QuickJS 字符串限制不匹配；`vm.runInThisContext` 在 Node 为 sloppy 的地方是 strict（`test-vm-not-strict`）；`vm.SourceTextModule` 缺失。此外，对声明 `const require` 的模块执行 `require(esm)` 会失败（影响 `test/common/index.mjs`，2 个测试）。
11. **栈/调用点文件名在构建间出现回归。** `util.getCallSites()` 在 12:08 构建上返回测试路径，在 13:06 构建上返回 `node_globals.js.txt`，破坏 `test-util-getcallsites-preparestacktrace`。值得一个专门的 harness 回归检查；套件能捕获它。

## 8. 建议的 harness 设计

### 布局与存储

- Harness 脚本：`tools/node-suite/`（runner、层级清单、shim 补丁、README）。不属于 `cargo test`。
- 语料缓存：仓库之外，例如 `%LOCALAPPDATA%\pir-node-suite\node-v24.22.1\` 或 `target/node-suite/corpus/`（gitignored）。83 MB 测试 + 51 MB fixtures；不要提交。
- 结果：`target/node-suite/runs/<git-rev>-<pir-mtime>/`，含 `results.jsonl`、每测试 `stdout.log`/`stderr.log` 和 `summary.json`。保留最近 N 次运行用于 diff。
- 获取：在与所声称 Node 兼容版本匹配的标签上做稀疏克隆；验证 `pir js --version` 并记录它。标签变化时重新克隆或 `git fetch --depth 1`。
- 准备：把 `test/{common,fixtures,parallel,...}` 复制到工作根并应用 3 行 `common/index.js` 补丁（或保留一个干净克隆、应用补丁、之后重置）。

### 执行

- 直接运行每个测试：`pir js <test-root>/parallel/<file>.js`。**不要**使用 boot/require 包装器：它会破坏 `process.argv[1]`、`require.main`、`__filename` 和 `getCallSites`。
- 每测试环境：`PIR_EXT_BYTECODE=0`、scratch `PIR_AGENT_DIR`（每个 worker 唯一）、`NODE_TEST_KNOWN_GLOBALS=0`、`TEST_THREAD_ID=<slot>`、`TEST_SERIAL_ID=<slot>`、`NODE_TEST_DIR=<slot dir>`、`NODE_COMMON_PORT=12346+<slot>`（不要设置 `TEST_PARALLEL`，它会让 `common.PORT` 抛错）。
- cwd：测试根（`.../test` 形状），与 Node 的 runner 足够接近。
- 超时：默认 120 s（Node runner 的默认值），smoke/PR 运行 60 s，pummel 6x。在 Windows 上杀死**进程树**（`taskkill /T /F`）；仅用 `timeout` 可能花 20 s 才能终止卡住的 pir 子进程，还会留下孙进程。
- 并行度：4-8 个 worker。每个 worker 有唯一的 tmpdir、agent dir 和端口。在约 130-160 ms 的启动中位数下，438 测试子集单线程花费 **200 s（3.3 分钟）**（p50 160 ms，p90 567 ms）；4,183 个测试单线程约 11 分钟，4 路并发约 3-4 分钟，不含慢/超时离群值。
- Flag：解析 `// Flags:` 和 `// Env:`。只运行无 flag 测试加一个 allowlist（`--no-warnings`、`--pending-deprecation`）；其余分类为 `FLAGS_UNSUPPORTED` 而不运行。`// Env:` 同理（记录下来）。
- 按清单启用/禁用层级：`A`（无 common）、`B`（common 核心）、`B-ext`（`common/crypto`、`repl`、`debugger`、...）、`C`（node:test/worker/child/flags）、`D`（排除）。默认 PR job：Tier A+B-core 纯 API；nightly：完整 Tier B；绝不 Tier D。

### 分类

`PASS`（退出 0，无跳过标记）| `SKIP`（`1..0 # Skipped`）| `TIMEOUT` | `ASSERT`（AssertionError）| `UNSUPPORTED_PIR`（“not supported by the pir extension runtime”）| `NODE_TEST_MISSING` | `INTERNAL_MISSING`（`cannot find package 'internal'`）| `FLAGS_UNSUPPORTED` | `SELF_SPAWN`（源码含 `process.execPath` 且超时）| `CRASH`（信号/退出 > 128）。存储首个错误行和完整 stderr。

关键的是，在参考 `node` 下对样本运行相同的语料副本（我们验证了全部 58 个；5% 的滚动样本足够），以证明失败是 pir 的，而非平台/语料错误。维护一个 Windows 跳过列表和一个基线 allowlist（`known-failures.json`），每个条目带一个 issue 链接；仅在基线之外的回归时让 job 失败。

### 使其不进入 `cargo test`

- 独立脚本/xtask：`./tools/node-suite/run.sh --tier b-core` 或 `cargo xtask node-suite`（不是内联 `#[test]`）。
- 仅 CI job（nightly 和 release-gate），读取缓存语料；测试时无网络。
- `#[ignore]` 仍会在 `cargo test -- --ignored` 下编译并运行；优先使用独立二进制/脚本以及一个从 Cargo 测试自动发现中排除或置于特性门控之后的 `tests/node-suite` 目录。

## 9. 回答“实际可用多少”

- **按原样、无 shim：** 4,183 个 parallel `.js` 中的 5 个（0.1%）；3 个通过。
- **加 vendored `common` + 3 行 + `NODE_TEST_KNOWN_GLOBALS=0`：** 审计时 2,640 个（63.1%）可由 harness 运行；其中 2,339 个只需 common/fixtures/tmpdir。在干净的 438 测试公开 API 子集上，96.3% 产生了有意义的结论；更早的构建通过 174 个（39.7%），固定的 6.4 运行通过 178 个（40.6%）。
- **加上适度的特性工作（`node:test` runner、自启动启动器、flag 解析器、worker 支持）：** 最多约 3,600 个（86%）变得可运行，但许多随后会因真实 API 原因而失败。`node:test` 现在是真正的进程内 runner；自启动启动器、flag 解析器和 worker 完整性仍是缺口。
- **对本面不可用：** 511 个（12.2%）internal/V8/inspector/addon 测试，加上 38 个 internet 测试、sequential 的大多数（`subprocess`/CLI）以及 pummel（压力）。
- **ESM：** 456 个测试是一个单独的、高价值的 10.9%；harness 现在会放置 `test/package.json` 入口边界，解决此处记录的父级相对导入失败。

底线：把 `test/parallel` 作为主语料，从 438 纯 API Tier B 核心开始，并随着面填充而扩充 allowlist。它不会给出单一的“Node 兼容”百分比，但会给出一个精确、可复现的缺口账本，且已经在暴露真实缺陷（子路径身份、`process.config`、弃用警告、`node:test`、FileHandle、stream 辅助函数、ESM 解析）。

## 10. 原型产物（仓库之外）与仓库内 harness

- 报告：`C:\wp\empty\_pir_node_wt\docs\node-test-suite-audit.md`
- 语料克隆：`C:\wp\empty\_scratch\node-suite-probe\node`
- 准备好的测试根：`C:\wp\empty\_scratch\node-suite-probe\work`（已打补丁的 `common/`、`fixtures/`、全部 `parallel` 测试）
- Runner：`run_proto.sh`、`run_list.sh`、`run_sample.sh`
- 58 测试结果（当前构建）：`proto-results5/results.tsv`；Node 验证：`node-58.tsv`（58/58 通过）
- 438 测试纯 API 结果（当前构建）：`clean-results2/results.tsv`
- 298 文件随机样本（更早构建）：`sample-results/results.tsv`
- 候选列表：`clean-candidates.txt`、`tiers-ab.txt`

可复用的 harness 及其基线现在位于仓库内（上面的原型
脚本仅作为历史产物保留）：

- `tools/node-suite/runner.py` —— 准备、运行、分类、汇总；记录二进制 sha256/mtime、套件标签、每测试时长和 shim 树稳定性。
- `tools/node-suite/tiers.py` —— 重建 Tier A/B/C/D 和 `baseline/tier-b-api.txt`（438）。
- `tools/node-suite/overlay/common-index-process-config.patch` —— 唯一的 `test/common` 改动。
- `tools/node-suite/baseline/known-failures.json` —— 6.4 中运行的 438 测试基线。
- 6.4 的原始运行：`C:\wp\empty\_scratch\ns-agent\runs\20261120-cabi-aot-final3`（稳定性运行另见 `-bytecode*`）。
