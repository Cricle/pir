# 测试 harness 地图

`tests/*.rs` 如何变成 cargo target，以及如何运行单个套件。
逐文件 → harness 的表**不**保存在这里：它会在每次新增测试时
过期。改为询问脚本：

```bash
scripts/which_harness.sh <suite|module|tests/path.rs>   # harness + ready-to-paste nextest command
```

## TL;DR

- `tests/*.rs` 与 `tests/suites/*.rs` **不是**每个对应一个 cargo target。
  `autotests = false` 关闭了 cargo 自动发现；取而代之，8 个生成的
  `tests/zz_merged_N.rs` harness 用
  `#[path = "..."] mod ...;` 把文件拉进来（`scripts/gen_merged_tests.ps1`）。
- 用 nextest 过滤器运行单个套件，例如
  `cargo nextest run -p pir-sdk --test zz_merged_3 -E 'test(<module>::)'`。
- 合并后的二进制在其测试之间共享**一个进程**，因此环境变量与
  进程全局 statics 可能相互影响。在 **nextest** 下运行完整套件
  （每测试一个进程），而不是裸 `cargo test`。

## 将测试与二进制其余部分隔离

按以下顺序优先：

1. **把目录/路径作为参数传入。** 几乎每个读取
   `PIR_AGENT_DIR`、`PI_PACKAGE_DIR` 或 home 目录的接缝也有显式
   形式（`*_in` / `*_with` / `*_at` / 一个 `with_agent_dir` 字段）。指名自己目录的测试
   不会与任何东西竞争：无锁、无守卫。
2. **取一个临时目录并删除它。** `tests/common::scratch_agent_dir`
   返回一个 drop 时移除的 `TempAgentDir`。测试手工构建的每个临时路径
   都应来自 `tests/common::unique_temp_path(label)`：该名称
   混合 pid（并发测试**二进制**）与进程级原子
   计数器（同一合并二进制**内部**的并行测试）。一个
   `{label}-{pid}-{nanos}` 名称并不唯一 —— Windows 上 `SystemTime::now()`
   以约 15.6 ms 系统 tick 步进，因此同一 tick 中读取它的两个线程会得到相同的纳秒，
   而后一个 `remove_dir_all` +
   `create_dir_all` fixture 会删除其兄弟的活跃目录（审计
   发现 TEST-4）。
3. **如果属性本身就是进程环境**（变量优先级、跟随环境的
   默认构建 session、继承它的子进程、
   以 `HOME` 为锚的扫描），让测试以拥有私有进程为前提，并用
   `tests/common::ProcessEnvPin` 固定变量：

   ```rust
   if crate::common::skip_without_nextest("suite::test") { return; }
   let _pin = crate::common::ProcessEnvPin::agent_dir(dir.path());
   ```

   `skip_without_nextest`（及其 `_home` / `_temp` / `_package` 孪生版本）在
   `NEXTEST_RUN_ID` —— nextest 的每次运行标识符 —— 已设置时通过，否则打印一行
   `SKIP`，指出逃生舱（`PIR_ALLOW_SHARED_PROCESS_*`）。
   `ProcessEnvPin` 在 drop 时恢复每个触及的变量，包括 panic 时。

   这里刻意**没有锁**：锁只能让一个文件与自身串行，
   而合并二进制中的其他每个套件仍可自由地重新指向同一变量
   （审计发现 TEST-2）。门禁就是全部机制 —— 无法获得私有进程的测试会报告 `SKIP`，
   而不是凭它可能竞争到的值通过。

4. **如果测试读取进程全局计数器/registry 或受时序约束，
   以同样方式设门禁。** 门禁不只针对环境变量：一个
   `AtomicUsize` 测试接缝（`entry_appended_wire_builds`）、进程级
   worker/child 表，以及断言第二次调用“立即”返回，
   都同样共享。当兄弟套件运行时断言无法成立时，它需要私有进程 ——
   而 `cargo nextest` 为每个测试提供一个。不要用锁或重试循环
   掩盖它：

   ```rust
   if crate::common::skip_without_nextest("suite::test") { return; }
   ```

   目前为止已设门禁：六个 `session_context_snapshot_cache::model_catalog_push_*`
   （凭据指纹会读取每个 provider key 变量）、
   `rss_a_entry_append_materialization`（全局 wire-build 计数器）、
   `sdk_extended::low_level_create_agent_session_…`、
   `mcp_integration::readiness_cache_backs_off_…`，以及上文列出的环境固定
   套件。

## 永远不要用 `sleep` 等待某个东西

`sleep` 不是同步。固定延迟要么太短（在负载机器上不稳定，且整套件并行运行时
*更*可能失败），要么太长（慢）。它还会隐藏测试实际依赖的东西。
改为等待**事件**：

| 等待 | 这样做 |
|---|---|
| 生产者写入/替换的文件 | `tests/common::wait_for_file(path, deadline, check)` —— 阻塞在 `notify` 目录 watch（即 `fs.watch` 背后的 crate）上，每事件重新运行 `check`。无轮询。 |
| 另一个 tokio 任务（同一运行时） | 在受截止时间约束的循环中 `tokio::task::yield_now().await`。绝不要在 `current_thread` 运行时上使用 `std::thread::yield_now`：它会停驻唯一的 driver，你等待的任务永远不会运行。 |
| 另一个 **OS** 线程（worker、dispatcher、进程） | 在受截止时间约束的循环中使用 `std::thread::yield_now()`，或生产者发出信号的 channel。`tokio` yield 无济于事：生产者不是 tokio 任务。 |
| 进程消失 / 端口释放 | 在截止时间下用 `std::thread::yield_now()` 重试。OS 没有“pid 消失”事件；截止时间就是失败边界。 |
| 外部进程观察到某事物 | 让生产者发出信号 —— 写一个 marker 文件（`wait_for_file`）、在 channel 上发送，或设置一个测试在截止时间下轮询的计数器。 |
| TTL/debounce 到期 | **将其重配置为零**，不要等它过去：`set_dialog_ttl(Duration::ZERO)` 使下一次 sweep 立即过期该条目。只有当经过的时长本身就是契约时才等待，并且那时对边界做断言。 |

截止时间是*失败边界*，不是延迟 —— 它只在生产者
从不交付时触发，其 panic 消息会指名正在等待的内容。如果你
发现自己写 `for _ in 0..N { sleep(..) }`，该循环是在建模一个
事件：给事件命名并等待它。

在 **fixture 内部**休眠（一个必须显得慢的 JS 工具、一个
不能内联完成的处理器）不同：用测试打开的 gate（一个 channel/semaphore）或
`yield` 来建模，从而让顺序保持确定
而不是取决于机器有多快。

## `tracing` 捕获可能因并发的 `with_default` 丢失一条记录

`tracing::subscriber::with_default` 会切换一个**线程局部** dispatcher，这是
在不触及二进制其余部分的情况下捕获单个测试日志行的正确工具。但它并非完全隔离：每次安装/移除
线程局部 dispatcher 都会调用 `tracing_core::callsite::rebuild_interest`，它在
那一瞬间从可见的 dispatchers 重新计算*进程全局*的 `MAX_LEVEL`
（`dispatchers::Rebuilder::for_each`）。如果另一个线程此刻正处于
自己的 `with_default` 窗口内，重新计算可能
临时将 `MAX_LEVEL` 降到 `WARN` 以下，于是无关线程上的 `warn!` 会在 callsite 处被短路，
任何订阅者都看不到它。

已观察到：`session_manager::warn_unparsed_line_preview_is_capped_and_ellipsized`
在 `g_agent` harness 中大约每 8-12 次运行失败 1 次，而在单独运行
（`-- <that test name>`）、单线程（`--test-threads=1`）或
nextest 下**从不**失败。它在未修改的树上可复现，因此那里的失败不是
被测变更的回归。

遇到这类失败该怎么办：

* 按名称重跑该单个测试。如果它单独通过、仅在完整二进制中失败，
  那就是这个竞争（或另一个共享全局竞争），不是你的变更。
* **不要**用更长的截止时间或重试来掩盖它：记录不是
  迟到，而是从未创建。
* 持久的修复是让发射器不依赖 `MAX_LEVEL` 来做断言 ——
  例如通过 harness 唯一全局默认安装的 `tracing_subscriber` layer 捕获，或
  对 loader 返回的值做断言，而不是对日志行。

## 为什么 N 个 harness 要花 N 次链接

每个 `[[test]]` target（包括每个 `zz_merged_N.rs`）都是自己的 crate，
静态链接整个 `pir-sdk`（QuickJS、SWC、…）。命名 `N`
个 harness 意味着 `N` 次链接步骤，而链接时间 —— 而非测试执行 —— 主导
构建。这就是为什么 `tests/` 下的 348 个文件被折进 8 个合并
harness 加 8 个显式 target：326 个手写根文件被拉入
harness（320 个按原样编译 + 6 个原件，其 `zz_shadow_*` 副本
被改为编译），16 个 `[[test]]` 条目总共产生那 8 + 8
个二进制 —— 326 + 16 + 6 个 shadow 副本 = 磁盘上 348 个文件。在添加
`[[test]]` 条目之前，检查测试能否加入现有 harness：每个
额外名称都会倍增链接阶段。

## Targets（`Cargo.toml` `[[test]]`）

| target | 路径 | 类型 | 拉入的根文件数 |
|---|---|---|---|
| `zz_merged_1` | `tests/zz_merged_1.rs` | 合并 harness | 64 |
| `zz_merged_2` | `tests/zz_merged_2.rs` | 合并 harness | 64 |
| `zz_merged_3` | `tests/zz_merged_3.rs` | 合并 harness | 64 |
| `zz_merged_4` | `tests/zz_merged_4.rs` | 合并 harness | 63 |
| `zz_merged_5` | `tests/zz_merged_5.rs` | 合并 harness | 52 |
| `zz_merged_6` | `tests/zz_merged_6.rs` | 合并 harness | 2 |
| `zz_merged_7` | `tests/zz_merged_7.rs` | 合并 harness | 2 |
| `zz_merged_8` | `tests/zz_merged_8.rs` | 合并 harness | 9（+6 shadow） |
| `g_durable_integration` | `tests/g_durable_integration.rs` | 独立 | 4 套件 |
| `worker_threads_real` | `tests/worker_threads_real.rs` | 独立 | 0 |
| `print_native_session` | `tests/print_native_session.rs` | 独立 | 0 |
| `resume_on_error` | `tests/resume_on_error.rs` | 独立 | 0 |
| `feature_off_surface` | `tests/feature_off_surface.rs` | 独立，`cli` | 0 |
| `sdk_consumer_surface` | `tests/sdk_consumer_surface.rs` | 独立，`sdk` | 0 |
| `sdk_consumer_embed` | `tests/sdk_consumer_embed.rs` | 独立，`sdk` | 0 |
| `rpc_export_off` | `tests/rpc_export_off.rs` | 独立；需要 `rpc` **且不**带 `export-html`，因此以 `--no-default-features --features rpc` 运行（默认 features 拉入 `tui` → `export-html`，套件编译为零测试） | 0 |

`tests/suites/*.rs` 不是 target：每个都由一个
`tests/*.rs` 包装器包含，后者又由某个合并 harness 包含，或被命名为
独立 target。durable 套件现在位于 `pir-durable` crate
（`crates/pir-durable/tests/`：`durable` target 折叠 42 个 `suites/durable_*.rs`
加 `pi_format_import`，`durable_storage` / `durable_trace_propagation` /
`durable_memcopy_bench` 是各自独立的 target）。四个需要真实 `SessionManager` / host runtime 的引擎链接集成
套件留在这里，折进
`g_durable_integration`。

## 被 shadow 的分配器源

一个测试二进制最多只能持有一个 `#[global_allocator]`。因此六个计数分配器
测试从 `tests/zz_shadow_*.rs` 编译 —— 字节相同的副本，
剥离了分配器声明，因为 `zz_merged_8` 安装了共享的
`dhat::Alloc`：

| 源 | 编译为 |
|---|---|
| `tests/compaction_peak_attribution.rs` | `tests/zz_shadow_compaction_peak_attribution.rs` |
| `tests/lane_e_streamed_peak.rs` | `tests/zz_shadow_lane_e_streamed_peak.rs` |
| `tests/lane_e_widen_attribution.rs` | `tests/zz_shadow_lane_e_widen_attribution.rs` |
| `tests/sdk_heap_profile.rs` | `tests/zz_shadow_sdk_heap_profile.rs` |
| `tests/session_projection_heap.rs` | `tests/zz_shadow_session_projection_heap.rs` |
| `tests/startup_heap_profile.rs` | `tests/zz_shadow_startup_heap_profile.rs` |

原件在磁盘上保持不变；只编译 shadow 副本。

## 组合源

`tests/fragments/sdk_round13_on_event.rs` 用 `include!` 被拉入 `tests/sdk_extended.rs`，
因此其测试编译进该文件的 harness，它自身不是
独立 target。

## 重新生成

`powershell -NoProfile -File scripts/gen_merged_tests.ps1` 会重写
harnesses **以及** `Cargo.toml` 中的 `[[test]]` 块；`-Check` 以只读方式将
磁盘上的文件与脚本会写入的内容做 diff。不要把任一形式作为文档
工作的一部分运行 —— 重新生成会重排每个根文件落入哪个
bin。`-Check` 不属于门禁电池或 CI。
