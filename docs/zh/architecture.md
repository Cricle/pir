# 工作区架构

pir 是一个小型 Cargo 工作区。引擎、终端前端和公共 facade 是独立的 crate，
因此可以在不触碰引擎的情况下新增另一个 UI——同时嵌入方仍然只依赖
一个 crate。

## Crates

| Crate | 目录 | 它拥有什么 |
|---|---|---|
| `pir-sdk`（lib `pir`，bins `pir`/`pir-minimal`） | `src/` | facade 以历史 `pir::...` 路径重新导出引擎，以及 `pir` 二进制 + CLI/pre-flight 代码，还有 `pir-minimal` profile。 |
| `pir-core`（lib `pir_core`） | `crates/pir-core/src/` | UI 无关的引擎：agent loop、providers、tools、config、plugins、extension runtime、protocol。不依赖终端或剪贴板。以历史路径重新导出 `pir-ai-types`、`pir-telemetry`、`pir-js-runtime`（作为 `pir_node`）以及（在默认开启的 `durable` feature 背后的）`pir-durable`；并始终将 `pir-session` 重新导出为 `session_manager`/`compaction`。 |
| `pir-session` | `crates/pir-session/src/` | 会话存储：append-only JSONL 会话树及其投影、分支/会话搜索、retention、`memmap2` 尾页读取器，以及构建其上的压缩算法。仅依赖 `pir-ai-types`；`session` feature 关闭持久化面（仍保留内存 session manager）。详见 `docs/crate-extraction.md`。 |
| `pir-js-runtime` | `crates/pir-js-runtime/src/` | 内嵌 QuickJS runtime 与 Node 兼容 shims（exec、child_process、node:sqlite 等）、预加载 JS prelude。由 `pir-core` 的 `extensions` feature 以 `pir_node` 路径重新导出；无引擎依赖。 |
| `pir-tui`（lib `pir_tui`） | `crates/pir-tui/src/` | 终端前端：crossterm 事件循环、渲染器、编辑器、主题、剪贴板。依赖 `pir-core`；引擎从不依赖它。 |
| `pir-phone-server` | `crates/pi-phone-server/` | 独立的 pi-phone session 多用户中继。不依赖 agent 引擎。 |
| `pir-plugin-api` | `crates/pir-plugin-api/` | 无引擎的 builtin 身份助手：名称表、`builtin:<name>` 路径助手和窄化的 `SessionContextSnapshot`。不依赖任何工作区 crate。 |
| `pir-protocol` | `crates/pir-protocol/` | 线协议：严格的 CBOR 子集编解码器、四字节长度前缀分帧，以及每个 client/server 信封的 schema 校验器。纯 `serde` + `serde_json` + `ciborium` + `thiserror`；无引擎类型，也无工作区依赖。`pir-core` 将其重新导出为 `pub use pir_protocol as protocol;`，因此 `crate::protocol::…` 和 `pir::protocol::…` 保持不变。可选 `server` feature（由 `pir-core` 的同名 feature 转发）为 RPC 分发所用的类型化编码器助手提供支持。 |
| `pir-telemetry` | `crates/pir-telemetry/` | 厂商中立的可观测性核心：span、属性、counter/histogram、W3C 传播以及可移植的 trace store。纯 `std` + `serde_json` + `uuid`；无引擎类型。`pir-core` 将其重新导出为 `pir::telemetry`（内部为 `crate::telemetry`）。可选 `store`（默认）和 `testing`（仅测试）feature。 |
| `pir-ai-types` | `crates/pir-ai-types/` | Provider 中立的 AI 值类型（`Message`、`Model`、`Usage`、`StreamOptions`、assistant 事件流）、AI 错误、provider HTTP 传输*接缝*、文本截断助手、磁盘 session 记录类型与摘要常量，以及流式工具参数镜像。`pir-core` 在其历史 `crate::ai::{types,error,transport,util,event_stream}`、`crate::text` 和 `crate::session_manager::types` 路径上逐一重新导出（`projection` 留在引擎中：它与 `SessionManager` 耦合）。 |
| `pir-durable` | `crates/pir-durable/` | 持久化对话/任务/文档运行时（`@earendil-works/pi-durable` 的原生移植）：JSONL + memory + SQLite 存储、session 内核、harness/scheduler 以及 pi 格式桥。仅依赖 `pir-ai-types`/`pir-telemetry`——绝不依赖引擎——并由默认开启的 `durable` feature 在 `crate::durable` 重新导出。自带 `sqlite` feature（默认）。 |
| `pir-builtins` | `crates/pir-builtins/` | builtin 元数据表：注册顺序、默认启用标志和宿主 feature 映射，全部在一张 `KNOWN_BUILTINS` 数组中。只依赖 `pir-plugin-api`，不依赖 `pir-core` 或任何实现 crate。 |
| `pir-builtin-*` | `crates/pir-builtin-*/` | 独立的 builtin 实现包。仅依赖 `pir-plugin-api` 和第三方 crate；不依赖 `pir`、`pir-sdk`、`pir-core` 或 `pir-tui`。 |
| `pir-native-shell` | `crates/pir-native-shell/` | 可选的 Native Shell/NSH 前端。其无头 reducer/bridge 依赖 `pir-core`；`desktop` 增加 GPUI 窗口宿主；`mobile` 暴露按目标设闸的 iOS UIKit/Android JNI 适配器边界，复用相同的 JSON 状态/命令契约。 |

依赖方向是单向的：

```text
pir-sdk ──▶ pir-core ──adapts──▶ pir-plugin-api
   │            │                     ▲
   │            ├──▶ pir-telemetry ───┤
   │            │        ▲            │
   │            ├──▶ pir-ai-types ────┤   (text, session types, partial mirror)
   │            │        ▲            │
   │            ├──▶ pir-session ─────┤   (JSONL tree + compaction)
   │            │        ▲            │
   │            ├──▶ pir-durable ─────┤   (the whole durable runtime)
   │            ├──▶ pir-js-runtime   │   (embedded QuickJS + node shims)
   │            ├──▶ pir-protocol     │
   │            └──▶ pir-builtins     (仅元数据)
   └──▶ pir-tui ──▶ pir-core
```

`pir-telemetry → pir-ai-types → {pir-session, pir-durable}` 链是严格单向的
（每一层只构建在其上方的层上）；`pir-protocol` 与 `pir-js-runtime` 是叶子节点，没有
工作区依赖。`pir-core` 在其历史路径重新导出这些 crate，因此不会有消费者看到这种拆分。
`pir-session` 自身的 `session` feature 只剥离 JSONL 持久化面；内存 session manager
仍然存在，因此 `--no-default-features` 构建仍是可运行的 agent。

没有任何抽取出的 crate 依赖引擎：方向始终是
`extracted ──▶ third party (+ pir-plugin-api)`，绝不 `extracted ──▶ pir-core`。
只有 `pir-tui` 和 `pir-native-shell` 指向 `pir-core`，而它们是前端，
而非引擎被抽取出的半边。`tests/version_consistency.rs` 的
`extracted_crates_never_depend_on_the_engine` 强制这一点，因此新的
抽取无法悄悄产生一条回边，从而重建单体并
颠倒发布顺序。

`pir-core` 在历史 `crate::telemetry`
路径（`pub use pir_telemetry as telemetry;`）重新导出 `pir-telemetry`，因此代码移出后，没有任何内部调用点、
也没有任何 `pir::telemetry` 消费者发生变化。该 crate 的可选
`store`（默认）和 `testing`（仅测试）feature 决定 trace
store 和内存 recorder 是否编译。

`pir-core` 依赖 `pir-builtin-*` crate 的纯逻辑（
修复流水线、todo 领域、BM25 排序器、mode/plan 状态、
fetch/chunk 助手、MCP 命名规则、agent 发现和结果
格式化）。运行时部分——QuickJS、SQLite/FTS5、rmcp 传输、
`AgentSession`、工具注册——留在 `pir-core`。`pir-core` 在其历史 `pir::plugins::...` 路径重新导出
每个 crate 的模块，因此没有任何嵌入方需要改动。

两层在运行时只通过 `pir-core` 自己的 `AgentPlugin` factory 交汇——没有
协议层的插件适配器。`pir_plugin_api` 只保留共享的身份助手
（`builtin_names`、`builtin:<name>` 路径助手、`SessionContextSnapshot`），
纯逻辑 crate 暴露普通函数与状态，宿主表面由引擎包装层拥有。
内置 catalog 只有一份：`pir_builtins::KNOWN_BUILTINS` 拥有全部元数据
（顺序、默认启用、replaceable、宿主 feature），`pir-core` 的
`BUILTIN_EXTENSION_FACTORIES` 只为已编译的行提供 factory 与 rewire 钩子。
两者都从 `pir_plugin_api::builtin_names` 读取名称，因此重命名只需改一处，
而不是同步修改一组字符串。其余的 host↔builtin 需求
（`mcp` 的 manager 句柄、`phone` 的 session 桥接、`tool-repair` 的配置）
在 `plugins/capabilities.rs` 中以 capability trait 表达，通过
默认的 `AgentPlugin` 访问器触达——绝不使用具体类型的向下转型。

`pir-core` 绝不能提及 `pir-tui`、`pir-native-shell`、任何渲染器或终端 crate。少数
带有天然 UI 半边 的引擎路径通过 `pir_core::host_hooks` 走。

## 保持单 crate 导入

外部代码和仓库的集成测试仍然书写
`use pir::...`：

```toml
# Cargo.toml of a consumer
[dependencies]
pir-sdk = "0.3"
```

```rust
use pir::sdk::AgentBuilder;
use pir::tui::TuiOverrides; // only with the `tui` feature
```

facade（`src/lib.rs`）执行 `pub use pir_core::*;`，并在 `tui` 背后执行
`pub use pir_tui as tui;`。`pir-sdk` 上的 feature 名称保持不变，并被
转发给拥有它的 crate（`session = ["pir-core/session",
"pir-tui?/session"]`，等等），因此每一个有文档记载的 `cargo build
--features ...` 命令仍然可用。

facade 还会把仅终端模块折叠回其历史
路径：

- `pir::coding_agent::session_pick` / `pir::coding_agent::bug_report`——实现
  位于 `pir-tui`，由 facade 的 `coding_agent` 模块重新导出。
- `pir::sdk::run_interactive_mode`、`InteractiveModeOptions`、`Keybindings`、
  主题助手——引擎拥有非终端 SDK；`pir_tui::sdk_parity`
  提供终端半边，facade 将其重新导出。

## 新增另一个 UI

新的前端就是一个新的工作区 crate。引擎中不会有任何变化。

1. 创建 `crates/pir-web`（或 `pir-gui`、`pir-remote`，……）：

   ```toml
   [package]
   name = "pir-web"
   # 继承工作区单源版本/edition，以及唯一声明的 `pir-core` 别名
   # （版本 + `default-features = false`）：新成员自己不写版本号，
   # 一次发版不会改到它。
   version.workspace = true
   edition.workspace = true
   rust-version.workspace = true

   [dependencies]
   pir-core = { workspace = true }
   ```

   然后把目录加进 `[workspace] members`。每条工作区内依赖边都已在
   `[workspace.dependencies]` 里声明过一次，新成员继承那个带版本的别名即可，
   不需要手写 path + version。

2. 通过其公共表面驱动引擎：
   - `pir_core::sdk`——精选的嵌入 API（`AgentBuilder`、`Agent`、
     `SdkEvent`），与任何外部嵌入方相同。
   - `pir_core::agent_session` / `agent` / `ai`——当 UI 需要直接控制时使用的
     更低层 session 和事件 API。
   - 只读宿主数据（`SessionManager`、settings、extension 句柄）是
     公开的；UI 代码不会通过 `pub(crate)` 垫片深入引擎内部。

3. 如果 UI 应参与引擎的可选宿主钩子，在启动时安装它们：

   ```rust
   use pir_core::host_hooks::{set_export_palette_provider, set_theme_registrar};

   pub fn install_host_hooks() {
       set_export_palette_provider(my_palette);       // session → HTML export colors
       set_theme_registrar(my_theme_registrar);       // contributed theme files
       set_keypress_waiter(my_keypress_wait);         // CLI migration pause
   }
   ```

   钩子是可选的；每条核心路径都有文档记载的无头回退。

4. 若要通过单一 SDK crate 将 UI 暴露为 `pir::web`（或类似名称），
   给 `pir-sdk` 增加一个可选依赖 + feature，并在 `src/lib.rs` 中重新导出该 crate：

   ```toml
   [features]
   web = ["dep:pir-web"]
   ```

   ```rust
   #[cfg(feature = "web")]
   pub use pir_web as web;
   ```

   这一步只是为了方便；UI crate 本身可以独立使用。

现有的 `pir-native-shell` crate 遵循这一模式：`--no-default-features` 暴露其平台中立的
`GuiState`/`NativeShellBridge` reducer 供测试和嵌入使用；`--features desktop` 增加 Native Shell/NSH + GPUI 窗口。
reducer 消费 `pir_core::sdk::SdkEvent` 并发出 JSON 安全的状态快照，
而 desktop 适配器只拥有 Native Shell 窗口和 `nsh/host` 消息边界。其发布者使用最新胜出的
`watch` 通道，因此缓慢的 GUI 消费者无法对 agent 施加背压；终端结算具有权威性，
且每次运行都携带单调递增的 id，以拒绝陈旧事件。

## 宿主钩子（引擎 → UI 接缝）

`pir_core::host_hooks` 是引擎提及 UI 关注点的唯一位置：

| 钩子 | 引擎用途 | 无头回退 |
|---|---|---|
| `ExportPaletteProvider` | session → HTML 导出主题颜色 | 内置深色样式表颜色 |
| `ThemeRegistrar` | `register_theme_files`（package/extension 主题） | 诊断信息：“loaded but not registered” |
| `KeypressWaiter` | 迁移通知“press any key” | 立即返回 |

`pir_tui::install_host_hooks()` 提供终端实现；`pir`
二进制在分发前调用它（且 `pir_tui::run` 会防御性地再次调用）。`ImageResizeOptions`/`resize_image` 移到引擎中，位于
`image-resize` 背后（由 `image-tools` 隐含，并由 `tui` feature 启用），
因此 TUI 的图像路径不再需要引擎了解 TUI。

## Feature 归属

- 引擎 feature 位于 `crates/pir-core/Cargo.toml`（名称与之前相同，
  去掉 `tui`/`image-protocol`）。两个内部 capability feature 让
  前端支持显式化，而不将前端拉入引擎：
  `image-resize`（`image` 编解码器）和 `ui-support`（编辑预览引擎
  与约束助手）。
- 终端 feature 位于 `crates/pir-tui/Cargo.toml`：`image-protocol`，
  加上转发到 core 的 `session`/`extensions`。
- `pir-sdk` 拥有面向用户的 feature 名称并转发它们；对消费者而言没有任何 feature
  改变含义。

## Features

`default = ["full"]`。agent 循环及其直接管线始终编译；其余表面都是 cargo
feature。关闭 feature 的构建必须可用：命令缺失或返回文档化的 off-error
（``this build was built without the `X` feature``），绝不 panic 或静默无效。
两处静默替换是有意的：`pir grep|sed` 在 feature 关闭时运行系统二进制；`brush`
关闭时 `bash` 工具启动外部 shell。`otel` 关闭不算替换：请求只是不带 trace 头
离开。

| Feature | 门控内容 |
|---|---|
| `cli` | clap argv；二进制最低要求；隐含 `print`/`rpc`/`export-html`，但不隐含 `tools` |
| `tui` | 终端 UI：事件循环、编辑器、渲染器、剪贴板、主题 |
| `session` | JSONL 持久化、尾页读取、发现 |
| `skills` | 技能发现/加载 |
| `extensions` | QuickJS、JS/TS + SWC、`node:*`、钩子/组件（隐含 `codemode`） |
| `codemode` | 仅 `codemode` 沙箱：最小 QuickJS，不拉 SWC/node:sqlite/node:zlib |
| `context-mode` | `ctx_*` Code Mode + FTS5/BM25（隐含 `extensions`） |
| `mcp` / `mcp-sd` | MCP 客户端 + 内置能力 / `pir mcp-sd` stdio 服务 |
| `server` / `client` | 内置服务端 / 远程客户端 |
| `subagent` | 原生 `subagent` 内置能力 + `/subagents` 覆盖层 |
| `mode` | 模式宿主（`/mode`、`/approvals`、分道、band/panel）；隐含 `foreman` + `plan` |
| `foreman`、`plan` | 两个内置模式插件；各自注册一条 `ModeDefinition`（见 `plugins/mode_registry.rs`） |
| `todo`、`memory`、`tool-search`、`tool-repair`、`phone` | 对应内置能力 |
| `jobs` | `pir jobs` + 脱离式 supervisor；由 `cli` 隐含 |
| `checkpoint-cli` | `pir checkpoint` argv 表面；由 `cli` 隐含 |
| `provider-openai`、`provider-anthropic`、`provider-google`、`provider-bedrock`、`provider-mistral` | 对应线适配器。`provider-openai` 还负责在普通二进制里从 `models.json`/目录构造纯 OpenAI 兼容 chat 适配器；该适配器的*类型*是核心，`pir-minimal` 无需任何 `provider-*` feature 即可流式运行 |
| `catalog` | 内嵌 provider 目录；由 `sdk` 隐含 |
| `tools` | 七个 `tool-*` 叶子（`read`、`bash`、`powershell`、`edit`、`write`、`ls`、`background`） |
| `grep-find` | 进程内 ripgrep `grep`/`find`；独立叶子，不由 `tools` 隐含 |
| `image-tools` / `image-protocol` | `read` 内联图片 / TUI 半块预览 |
| `brush` | `bash` 工具的内嵌 bash 兼容 shell（`pir __brush`）；关闭时工具启动外部 shell |
| `env` | 仅文件监视依赖（`notify`、`ignore`），自身没有表面 |
| `env-daemon` | `pir env-daemon` 文件操作 worker（隐含 `env`） |
| `js-jit` | extensions 的 QuickJS JIT 后端；默认关闭，开启后也要 `PIR_EXT_JIT=1` 选策略才生效 |
| `otel` | provider 请求上的 W3C trace-context 注入；不新增依赖 |
| `mimalloc-alloc` | 进程分配器换成 mimalloc（性能 A/B 用） |
| `durable` | `pir-durable` 会话/任务/文档运行时，再导出为 `crate::durable`；默认开启，精简嵌入可关闭 |
| `sdk` | `pir::sdk` facade |
| `sdk-testkit` | 离线 SDK test doubles（`pir::sdk::testing`）；opt-in，不属于 `full` |
| `telemetry-testing` | 仅测试用的 telemetry 钩子（从不是发行表面） |
| `full` | 所有发行 feature；排除 `sdk-testkit`、`otel`、`js-jit`、`telemetry-testing`、`mimalloc-alloc` |

**默认工具装载。** 没有 `--tools` / `defaultTools` 的 full 构建只声明上游 pi 的
四个工具：`read`、`bash`、`edit`、`write`。其余核心内建工具（`grep`、`find`、
`ls`、`bg_status`、`bg_abort`、`powershell`）保持注册、可调用但不声明；默认不加载
任何 builtin 插件。显式 `--tools` / `defaultTools` / `+名称`/`-名称` 优先，
`--tools <工具>` 会按需带上拥有该工具的 builtin。`--perf-profile efficient`
在同样的四工具面上加输出/回合预算。

**精简 profile：**

| Profile | Feature 集 |
|---|---|
| `full` | `default = ["full"]` |
| `minimal` | `--no-default-features`（没有同名的 feature）；构建 `pir-minimal`（一个 OpenAI 兼容 provider、`read_file`、内存会话） |
| `no-js` | `cli,tui,env,env-daemon,server,client,subagent,tool-repair,tool-search,todo,memory,context-mode,phone,provider-*,tools,grep-find,image-tools,session,skills` |
| `tui-slim` | `cli,tui,tools,provider-openai,provider-anthropic,session,skills` |
| `sdk-headless` | 裸核心 + 所需 `provider-*` / `sdk` |

**验证。** `bash scripts/feature_matrix.sh` 断言 136 次 cargo 调用：96 个根包行
（67 库、19 二进制、2 个 SDK 消费者、8 个运行时 smoke）与 40 个支持 crate 行。
除 `default`/`full` 外，每个可选根包 feature 都有自己的
`cargo check --lib --no-default-features --features <f>` 行；例外是 `js-jit`
（由 `all-features` 行覆盖）、仅测试用的 `telemetry-testing`、opt-in 的测试替身
add-on `sdk-testkit`（裸 `minimal` 行就是 `--no-default-features` profile）。
`mimalloc-alloc` 的开关在 `src/main.rs`，所以它的行是 `bin(cli,mimalloc-alloc)`。

各行按 `MATRIX_JOBS`（默认 4）分片并行，每片有自己的 target 目录；
行集合、flags 与断言和串行运行完全一致。单行即使 target 目录已热也要
22–26 秒，因为 feature 变化会重建 `pir-core`，所以并行是唯一的手段
（`MATRIX_JOBS=1` 恢复串行）。

Windows 的 CI 测试 job 用的是同一个思路：八个并行的 matrix job，各跑一组，
而不是在一个 runner 上串行跑八组。第 `N` 组仍占据 `pir-sdk` 集成目标里
`i % 8 == N-1` 的那一片，和它原来的串行位置完全相同；19 个工作区 crate 也按
同一条规则分桶——只并行集成步骤的话，每个 runner 还是会跑全部 19 个 crate，
最慢的那个 crate 依旧决定整体墙钟。`CI_FULL_SERIAL=1` 把矩阵收成一个 job、
循环同一份分组列表，所以串行回退走的是同一段代码，而不是另抄一份会走样的 job。

## 测试与脚本路径

`tests/*.rs` 与 `tests/suites/*.rs` 并不是每个文件一个 cargo target：`autotests = false`
关闭了自动发现，生成的 `tests/zz_merged_N.rs` harness 通过 `#[path = "..."] mod ...;`
把文件拉进来。`scripts/which_harness.sh <suite|tests/path.rs>` 会打印某个文件所属的
harness 与可直接粘贴的 `cargo nextest` 过滤命令；映射的唯一来源是生成器
（`scripts/gen_merged_tests.ps1`），因此不在正文里重复整张表。

过去遍历 `src/` 的闸门现在知道新的根：

- `tests/unsafe_gate.rs` 使用完整的工作区相对键扫描 facade、引擎、TUI、phone-server 和
  native-shell 源根。
- `tests/suites/source_hygiene.rs` 覆盖 facade、引擎和 TUI 根；
  phone-server/native-shell 由 crate 级 `deny(unsafe_code)` 保护。
- 读源码的测试显式使用 `crates/pir-core/src/...` / `crates/pir-tui/src/...`。
- 编译进二进制的资源留在引擎的 `crates/pir-core/assets/` 处；引擎的
  `include_bytes!`/`include_str!` 路径是包本地的。

## 文件大小：既有债务与针对新工作的规则

原先超过 5,000 行的九个源文件已拆成模块树。每个文件保留原路径作为
facade，承载类型、常量与 imports，并用 `pub use <child>::*` 再导出子模块
（与 `markdown.rs` + `markdown/`、`agent_session.rs` + `agent_session/` 同一布局）；
子模块放在同名目录中，以 `use super::*` 开头。拆分后 `crates/*/src` 中已无
超过 5,000 行的文件。原先的巨无霸现在是：
`pir-tui/src/terminal.rs` 34.5k → 3.7k + 35 个模块、
`pir-core/src/plugins/builtin/mode/mod.rs` 7.9k → 1.8k + 29、
`pir-core/src/coding_agent/print.rs` 7.8k → 1.5k + 16、
`pir-session/src/session_manager/mod.rs` 7.7k → 0.5k + 32、
`pir-core/src/plugins/builtin/mcp.rs` 5.7k → 0.5k + 23、
`pir-tui/src/messages.rs` 5.8k → 1.0k + 15、
`pir-tui/src/core.rs` 5.5k → 1.4k + 20、
`pir-core/src/agent/agent_loop.rs` 5.5k → 2.9k + 13 以及
`pir-tui/src/altscreen_search.rs` 5.3k → 1.0k + 17。

仍有四个源文件超过 3,000 行（在此树上测量；`wc -l` 覆盖
`crates/*/src` 和 `src`）：
`pir-tui/src/terminal/event_loop.rs`（4.3k，单个 `run` 函数）、
`pir-tui/src/terminal.rs`（3.7k）、
`pir-tui/src/editor.rs`（3.6k）以及
`pir-core/src/plugins/host.rs`（3.2k）。它们都是单个巨型函数或固有
`impl`；拆分属于独立且对行为敏感的工作，刻意不混入这次机械性批次。

后续的拆分批次用同样的 facade 模式处理了下一层：
`pir-core/src/agent_session/plugin_services.rs` 3.5k → 0.4k + 6、
`pir-core/src/plugins/builtin/context_mode/index.rs` 3.5k → 0.1k + 8、
`pir-core/src/coding_agent/tools/shell_pool.rs` 3.3k → 0.2k + 5、
`pir-tui/src/stdin_buffer.rs` 3.4k → 0.3k + 6、
`pir-core/src/mcp/oauth.rs` 3.0k → 0.1k + 6、
`pir-core/src/agent_session/providers.rs` 3.3k → 0.02k + 6、
`pir-core/src/agent_session/session_ctx.rs` 3.3k → 0.05k + 6、
`pir-core/src/agent_session/prompt_loop.rs` 3.3k → 0.04k + 10、
`pir-durable/src/harness/generation.rs` 3.1k → 0.2k + 6、
`pir-durable/src/harness/engine/mod.rs`（公开路径 `harness::harness`）
3.1k → 0.9k + 6、
`pir-durable/src/harness/scheduler/mod.rs` 3.4k → 0.2k + 17、
`pir-core/src/mcp/manager.rs` 3.1k → 0.1k + 6、
`pir-core/src/plugins/builtin/mcp.rs` 3.2k → 0.5k + 23、
`pir-session/src/session_manager/mod.rs` 3.2k → 0.5k + 32、
`pir-core/src/plugins/codemode/settings.rs` 2.0k → 0.01k + 4、
`pir-core/src/plugins/codemode/worker.rs` 1.8k → 0.09k + 4 以及
`pir-core/src/plugins/codemode/extension_route.rs` 1.1k → 0.03k + 8。

**针对新工作的规则：不要向这些文件添加内容。** 把新代码放入新
模块，并让大文件只保留被移出的调用点。让现有 `impl` 保持连贯的几行
是狭窄的例外。

**进一步拆分刻意不在此处排期。** 拆分是一项大型机械性
改动，会淹没与它一同落地的任何评审。做的时候一次只拆一个文件，
用上面的 facade 模式保持公开路径稳定，不要混入行为改动。

## 验证拆分

```sh
# Engine only (no terminal dependency)
cargo check -p pir-core --no-default-features --features sdk

# Engine + terminal UI
cargo check -p pir-tui

# The single-crate consumer surface (library)
cargo check -p pir-sdk --lib --no-default-features --features "tui,sdk"

# The binary
cargo check -p pir-sdk --bin pir
```
