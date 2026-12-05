# 运行时支持矩阵

Node/V8 表面当前的支持程度，依据 shims/host 代码与已记录的
Node-suite 运行。这是一份覆盖台账，不是兼容性百分比。

## 验证基础

- **最新固定运行（2026-11-22，第 7 轮迭代）：** 在
  plugin-index/cache 源码优化之前，最后一次成功的 release-fast/AOT 树是 `_scratch/ns-fs/full-plugin-final`：438 个选定用例，
  **430 PASS、0 ASSERT、0 ERROR、0 TIMEOUT、8 SKIP**。当前优化树有源码/调试
  聚焦证据（Node 7/7、loader 17/17、extension runtime 40/40）与刚生成的 89 个 AOT blob，
  但其最终的 release-fast 链接在此环境中未完成；不声称新的 AOT 数字。
  插件规模验收范围是合成的 N=1/10/100 目标；N=500/1000 不在本
  迭代范围内。真实的 100 插件结果仍为 88/100 加载成功（见 REPORT.md §7b）。
- **测量修正：** 早先 410-PASS 的运行存在部分虚高：`process.chdir`
  抛错，因此 `test/common/tmpdir.js` 的 `process.on('exit')` 清理先抛错，之后每个
  exit 监听器 —— 包括 `common.mustCall` 的最终计数检查 —— 对任何使用
  `tmpdir` 的测试都被跳过。`process.chdir` 现已实现（运行时 cwd 覆盖），exit 事件
  重入安全，`mustCall` 检查会运行；423 基线是首个启用这些检查的运行，
  第 4–5 轮迭代补齐了它暴露的缺口（fs stream 生命周期、paused readable +
  readline、V8 字符串上限、Buffer DEP0005 栈、WHATWG BYOB 背压）。
- **定向测试**覆盖 438 测试公共 API 子集排除的领域（v8、vm、sqlite、http、
  child_process、worker_threads、node:test）；见下表各行。
- 更早的固定运行（`ns-agent/runs/20261120-cabi-aot-final3`、`node-release-audit-UrPHDC`、
  `ns-iter2`）仅作为历史基线。

## 矩阵

| 领域 | 状态 | 验证方式 | 已知缺口 |
|---|---|---|---|
| `fs` | partial | 438 套件 `fs` 族：164 个测试，**157 PASS**（96%）；`tests/node_surface.rs::fs_parity`、`tests/fs_numeric_open_flags.rs`、`tests/fs_watch_*.rs` | 本轮实现：Node 形状的 `ReadStream`/`WriteStream` 生命周期（构造时真正打开 fd、异步 `finish`/`close`、destroy 后仍投递 `open`、`autoClose:false` 下显式 `close()`、writev 批处理、`options.fs`/monkey-patched `fs` 路由、AbortSignal）、基于 `FileHandle` 的读/写流、`fs.statfs`/`statfsSync`、`fs.lutimes`/`lutimesSync`、目录上的 `utimes`、目录 `fsync` 视为 no-op、非特权目录 junction + ADS-marker 文件链接（stat/lstat/readlink/exists/utimes/unlink）、仅 entry 操作（unlink/rmdir/rm/rename 源/lutimes）的符号链接叶子围栏豁免、>2 GiB 读取的 `ERR_FS_FILE_TOO_LARGE`，以及 `process.chdir`。仍已知：`fs.watch` 是轮询快照 diff（负载下事件合并行为不同）；模拟文件链接对 `open`/`readFile` 不透明（Windows 文件符号链接需要 SeCreateSymbolicLinkPrivilege）；`chown`/`fchown`/`lchown` 在 Windows 上是 no-op；`fs.statfs`/`statfsSync` 与 `fs.lutimes`/`lutimesSync` 现已在**两个**平台上实现 —— Windows 通过 `GetDiskFreeSpaceW` 与 `FILE_FLAG_OPEN_REPARSE_POINT`，Unix 通过 `libc::statvfs` 与 `libc::utimensat(AT_SYMLINK_NOFOLLOW)`（`pir_node/modules/fs.rs`）；本行过去记录的仅 Windows 的 `statfs`/`lutimes` 缺口已关闭；对模拟文件链接的 `lstat` 只在取得元数据之后才读取 marker 流，因为该探测算作一次读取，而 Windows 在读取时刷新最后访问时间（否则 `lstat` 会报告探测的 atime，而不是 `lutimes` 刚设置的值）；所选测试之外还有一些 fd/EBADF 边界。 |
| `fs.promises` | partial | 包含在 164 测试 `fs` 族中（`test-fs-promises-*`）；`tests/node_surface.rs` | FileHandle 方法表面以及 `lutimes`/`statfs` 与 `createReadStream`/`createWriteStream` 可用；`FileHandle` 流使用 `handle.read`/`handle.write`，遵循 AbortSignal（带 `cause`），并将 `handle.close()` 与流关闭耦合。Abort reason/cause 与非法信号校验与 Node 一致。 |
| `stream` | partial | `stream` 族：145 个测试，**145 PASS**；`tests/stream_shim_contract.rs`、`tests/suites/extensions_events.rs` | Consumers/compose/pipeline、算子（`take`/`drop`/`filter`/`map`/`flatMap`，并发 + AbortSignal 拒绝）、事件名播种、`removeListener('readable')` next-tick 流、paused `Readable`（`readable`/`read(n)`/`unshift`、readline 行拆分）以及基于拉取的 WHATWG pad（带 pause/desiredSize 背压与真实 BYOB 读取的字节流门面）都通过选定测试。更宽的边界仍在：pad 不是规范完整的 `ReadableStream`（`tee`/`pipeThrough`/流式 `_write` 背压为近似实现），且 `fs` 读流会缓冲整个文件而非流式处理。 |
| `buffer` | partial | `buffer` 族：47 个测试，**46 PASS** + 1 个平台 SKIP（>2 GiB 分配）；`tests/node_shims.rs`、`tests/differential_node.rs`、`tests/node_tests_wave_b.rs` | 数值读/写族、`isAscii`/`isUtf8`（含 `structuredClone` 传输）、`writeInt`/`writeUInt` 范围文本、`inspect` 身份与 Uint 拼写均一致。V8 2^29−24 字符串上限（`String.prototype.repeat` RangeError）随全局 `Buffer` 回填一起安装，`new Buffer()` 的 DEP0005 警告携带 `vm.runIn*Context` 文件名，用于 node_modules 抑制与栈报告。选定范围之外仍剩：`buffer.transcode` 抛出 `ERR_NOT_SUPPORTED`（只存在 utf8/hex/base64/latin1/utf16le codec）。 |
| `zlib` | implemented | `zlib` 族：48 个测试，**48 PASS**；`tests/zlib_crypto_shims.rs`、`tests/zlib_native.rs`、`tests/crypto_zlib_alignment.rs` | Brotli 自定义字典、解码器错误码、非终结化 `finishFlush`（部分输出）、带忽略尾部垃圾的多成员 gunzip 与流字典错误均通过。解压流（`Inflate`/`InflateRaw`/`BrotliDecompress`）现运行在**有状态 host 解码器 session** 上（`crates/pir-core/src/pir_node/modules/child/zlib_stream.rs`）：`write()` 可以完成帧并结束可读侧而无需 `end()`，输出在可读高水位处停止并从同一解码器状态恢复（16 GB brotli 用例不再缓冲），且 `bytesWritten` 是解码器已消费的 `total_in`。codec crate 为 brotli 9.1.3（brotli-decompressor 6.3.2），其非法块代码与 Node 捆绑解码器一致（`-17 BLOCK_SWITCH`）；先前 `-9 BLOCK_LENGTH_1` 的不一致已消失。`zstd` 流仍使用整输入 codec。 |
| `url` | implemented | `url` 族：2/2 PASS；`tests/node_shims.rs` | `pathToFileURL`/`revokeObjectURL` 校验与格式化一致；`URLPattern` 仍是 `ERR_NOT_SUPPORTED` 存根（在 438 选择之外）。 |
| `util` | implemented | `util` 族：8/8 PASS；`tests/node_tests_wave_b.rs::util_call_sites_and_deprecate_contract`、`tests/node_surface.rs` | `inspect`（包括长期运行结构）、`parseEnv`、`getCallSites`/`prepareStackTrace` 与 `diff` 通过所选测试；超出这些的奇特 inspect 格式化不在声称范围内。 |
| `querystring` | implemented | `querystring` 族：2/2 PASS；`tests/differential_node.rs`、`tests/perf_parity.rs` | 无已知套件缺口。 |
| `events` | implemented | `events` 族：5/5 PASS；`tests/suites/extensions_events.rs`、`tests/node_tests_wave_b.rs::events_unhandled_error_and_async_resource_contract` | `EventTarget`/`AbortSignal`、`setMaxListeners`/`getMaxListeners`、`onceWrapper.listener` 计数与 async-resource 契约均通过。未捕获的模块求值错误现在经由 `process.on('uncaughtException')` 路由，并带 V8 形状的栈。 |
| `assert` | implemented | `assert` 族：4/4 PASS；`tests/assert_shim.rs` | CallTracker（`report`/`calls`/`verify`）、校验与错误形状通过所选测试。 |
| `path` | implemented | `path` 族：11/11 PASS；`tests/node_surface.rs::path_os_parity` | 子路径身份、`path.win32.normalize('COM9.')`、`dirname`/`relative` 边界情况均通过；启动时用实时命名空间对象播种 `path/posix`/`path/win32`。 |
| `string_decoder` | implemented | `string_decoder` 族：2/2 PASS；`tests/node_surface.rs`、`tests/differential_node.rs` | Fuzz/ASCII 语义通过所选测试。 |
| `v8` | partial | `tests/v8_diagnostics.rs`（3 个测试：heap statistics、uncapped/GCProfiler、expose-gc） | 仅诊断表面。`getHeapStatistics` 映射 QuickJS 字节数；10 个 V8 字段为零占位。`GCProfiler.start/stop`、heap snapshots、`Serializer`/`Deserializer`、`serialize`/`deserialize`、`queryObjects`、`startupSnapshot.*` 与 `startCpuProfile` 抛出 `ERR_NOT_SUPPORTED`；`setFlagsFromString('--expose-gc')` 只影响新的 vm 上下文。 |
| `vm` | partial | `tests/node_surface.rs::vm_sandbox_semantics`；审计 `test-vm-not-strict` | 同 realm sandbox 近似，而非真正的上下文隔离：顶层 `var`/函数声明不会持久化在 sandbox 上，隐式全局会逃逸，`let`/`const` 为每次运行独立，`timeout`/`codeGeneration`/`cachedData` 被接受但忽略。`SourceTextModule`/`SyntheticModule` 抛出 `ERR_NOT_SUPPORTED`；`runInThisContext` 在 Node 为 sloppy 处为 strict；`runInNewContext` 的文件名无法到达真实栈帧（它们仅在运行期间发布，以便 Buffer DEP0005 shim 能报告调用点）。 |
| `sqlite` | partial | `tests/sqlite_shims.rs`（DatabaseSync CRUD/types、FTS5、better-sqlite3、多句柄、文件围栏）；审计 `test-sqlite-config` | 核心 `DatabaseSync`/`StatementSync` 与 `better-sqlite3` 消费表面是真实的。`backup`、`Session`、`createSession`/`applyChangeset`、`function`/`aggregate`、`loadExtension`、`serialize`/`deserialize`/`setAuthorizer` 与 `limits` 按 shim 已记录的缺口抛出。 |
| `http` | partial | `tests/http_shims.rs`、`tests/http_poll_pacing.rs`、`tests/http_body_stream_chunks.rs` | 真实客户端与回环 HTTP/1.1 服务器。无 TLS 服务器（`https.createServer` 抛出），`net.Server` 属抛出层（http.Server 是自定义镜像），`http.WebSocket` 与 `http._connectionListener` 抛出，`Agent.createConnection` 抛出，且请求体在发送前聚合（无流式 `write`）。 |
| `child_process` | partial | `tests/child_process_stdio.rs`、`tests/child_process_stream_encoding.rs` | `fork`/IPC 不支持；`_forkChild` 抛出 `ERR_NOT_SUPPORTED`；`spawnSync` 继续排空但在超过 8 MiB 后丢弃最旧字节并置 `truncated: true`；自 spawn 必须使用 `<pir> js <file>`（`process.execPath file.js` 会启动 agent）。 |
| `worker_threads` | partial | `tests/worker_threads_real.rs`（eval/file worker、workerData、消息、terminate、克隆拒绝、邮箱上限） | 每个 worker 一个 OS 线程 + 独立 QuickJS 运行时；消息桥是 JSON/最小结构化克隆（functions/symbols/class instances/cycles 抛出 `DataCloneError`，无 transferList/TypedArray 转移）。`moveMessagePortToContext` 与 `postMessageToThread` 抛出 `ERR_NOT_SUPPORTED`；每方向 8 MiB 邮箱丢弃最新的数据消息。 |
| `test`（`node:test`） | partial | `tests/pir_js_runner.rs::node_test_*`、`tests/node_surface.rs` 表面名锁定 | 真实的进程内 `test/describe/it` 运行器，带 hooks、`t.plan`、子测试、mocks 与 TAP 输出。Snapshot 断言与 `mock.module` 抛出 `ERR_NOT_SUPPORTED`；没有 `--test` 文件发现 CLI。 |

## 剩余未通过测试（0 + 8 个平台/基础设施 skip）

所选 430 个可执行用例中的每个测试都通过。八个 SKIP 是平台/内存
条件（仅 macOS/Linux 的测试、符号链接权限、>2 GiB Buffer 分配），而非
实现缺口。

## 结论计数

- implemented：8（`assert`、`events`、`path`、`querystring`、`string_decoder`、`url`、`util`、
  `zlib`）；每个都是其选定 438 测试的 100%
- partial：11（`fs`、`fs.promises`、`stream`、`buffer`、`v8`、`vm`、`sqlite`、`http`、
  `child_process`、`worker_threads`、`test`）
- unsupported：0（没有列出的领域完全缺失；会抛出的子表面已在上文指出）
