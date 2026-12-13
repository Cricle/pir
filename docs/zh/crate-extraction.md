# 进一步的 crate 抽取与 SDK feature 控制

这是 `pir-js-runtime` 抽取的后续工作。前者的目标是一个不依赖 `pir` 即可运行
的 JS runtime；这里的目标不同：**让 SDK 嵌入方能够把整个子系统编译掉**——
“压缩我不要了”“session 我不要了”——让它的代码和依赖都从构建图中消失。

动手前实测的状态（`pir-core/src` 约 29.4 万行）：

- 大部分大型子系统**已经**有 feature 开关：`mcp`、`env-daemon`、`client`、
  `server`、`jobs`、`shell_embed`、`skills`、`sdk`、`foreman`、`native_cli`、
  `subagent`、各 builtin、`extensions`、`brush`、`context-mode`。feature-off
  构建已经会省略它们。
- **完全没有开关**的模块是 `session_manager/`（14.1k 行——`session` 只控制
  `memmap2`，不控制模块本身）、`compaction/`（7k——任何地方都没有 feature）、
  `env_client/`（7.3k）、`checkpoints.rs`（1k），以及
  `diagnostics.rs`/`cache_warmer.rs`（663/272 行）。

## 抽取了什么

### 1. `pir-session` —— 会话存储（21.5k 行）

新的 workspace 成员，包含：

| 模块 | 行数 | 内容 |
|---|---|---|
| `session_manager/` | 14,115 | append-only JSONL 会话树、投影、分支/会话搜索、retention、尾页读取器 |
| `compaction/` | 7,014 | 触发判定、切点、摘要器、分页 + 分支压缩 |
| `process_probe.rs` | 195 | 跨平台 pid 存活 + 启动 token |
| `file_identity.rs` | 234 | `(dev, ino)` / `(volume serial, file id)` 文件身份 |

依赖：`pir-ai-types`、`serde`、`serde_json`、`regex`、`tokio`、`tracing`、
`uuid`、`memchr`、`libc`（Unix）、`windows-sys`（Windows）。**没有 `pir-core` 边**
——由 `cargo tree -p pir-session | grep -c pir-core` → `0` 以及
`tests/version_consistency.rs::extracted_crates_never_depend_on_the_engine` 验证。

`pir-core` 在所有历史路径上用 `pub use` 重新导出
（`crate::session_manager::…`、`crate::compaction::…`、`crate::process_probe::…`、
`crate::file_identity::…`），因此没有调用点、也没有 `pir::…` 消费者需要改动。
275 处 `AgentSessionConfig { … }` 字面量保持不变。

### 2. `pir-ai-types` —— 必须先移动的三块叶子

抽取需要先打断三条否则会形成 crate 环的边。三块都落进已有的 `pir-ai-types`
crate（没有新建 crate）：

- **`paths`** —— `agent_dir`、`home_dir`、`resolve_path_str*`、
  `encode_cwd_dir_name`、`sessions_dir*`、`default_session_dir_path*`。纯路径
  计算；四个历史包装函数（`ai::providers::agent_dir`、
  `coding_agent::context::agent_dir`、`session_manager::agent_dir`、
  `pir_js_runtime::paths::agent_dir`）现在都委托给它。
- **`seam::{CompactionFn, CompleteFn}`** —— loop 的压缩 hook 和摘要器回调。
  纯签名类型，打断 `compaction ↔ agent::agent_loop` 环。
- **`tokens`** —— Unicode 感知的 token 估算器
  （`estimate_request_context_tokens`、`estimate_message_tokens` 等）加上
  `CompactionConfig` / `CompactionResult` 数据类型。估算器打断了
  `ai::provider → compaction` 反向边（`clamp_max_tokens_to_context` 每次请求
  都会调用其中一个）；数据类型让 `AgentSessionConfig` 字面量在所有构建里都可命名。

`threshold_model_for` 和 `settings_compaction_config` 无法移动：它们命名了
`ProviderRegistry` 和 `Settings`，两者都是引擎内部的。它们现在位于
`agent_session/compaction_settings.rs`，并在 `coding_agent::print` 保留历史重导出。

## feature 的故事——以及一个诚实的限制

用户给出的两个例子得到不同答案：

| 想要 | 开关 | 结果 |
|---|---|---|
| “session 我不要了” | `--no-default-features`（或省略 `session`） | ✅ `SessionManager` 仍以可工作的**内存** session 存在（`pir-session` 内已有的 `session`-off stub，57 处 `cfg`）；JSONL 持久化、发现、retention 和 `memmap2` 尾页读取器消失。没有调用点改变形状。 |
| “压缩我不要了” | — | ⚠️ **不能独立关闭。** `compaction` 是 `session` 的 marker alias；两者一起开启。 |
| “两个都不要” | `--no-default-features` | ✅ 最小 SDK profile；持久化面被裁剪为内存 stub，压缩的用户态路径被禁用。注意：压缩**算法模块**仍会编译——`pir-session::compaction` 无条件导出，因为引擎的 `AgentSession` glue 仍命名其类型（见下文）。实际从构建图移除的只有持久化代码。 |

**为什么压缩不能单独关闭。** 引擎的 `agent_session/compact.rs` 有 2,051 行
`impl AgentSession`，它不是一个包边界——它命名了整个 session 结构体。一次
feature-off 测量发现从 `prompt_loop`、`stats`、`events`、`session_store`、
`session_commands` 和 `agent_session.rs` 到约 **25 个算法类型**
（`BorrowedCompactionPreparation<'a>`、`CutEntryRef<'a>`、`ProjectedEntry`、
`SummarizationRetryObserver`、`CompactionFn` hook 等）有 **44 处编译期引用**。
每一处调用点都位于压缩禁用时不可达的分支内（`compaction_config() == None`），
但 Rust 仍要求这些类型存在。让该组合编译，要么把整个算法类型系统复制成 stub，
要么在六个文件里加几十处 `#[cfg]` 分叉——这种代码分叉违背干净抽取的初衷。
按本工作中记录的决定，该组合**不受支持**；`compaction` 与 `session` 共享开关。

`compaction` 这个 feature 名保留为 alias，避免任何 manifest 失效；单独启用它
也会打开 `session`。

## 其他——刻意不抽取的部分

| 子系统 | 大小 | 为何保留 |
|---|---|---|
| `mcp/` + `plugins/builtin/mcp.rs` | 12.7k + 5.7k | 已完全 feature-gated。`mcp` feature 隐含 `extensions` 是多余的（对 `crate::extensions` 零代码引用）但无害：移除它并不会省下 `mcp` 开关未控制的东西。host 侧桥接留在引擎。 |
| `ai/` | 50.2k | 引擎主体：provider wire adapter、鉴权流程、config_value 解析都伸进 `plugins`、`agent`、`coding_agent`。抽取只会重建单体。各 provider 已有 feature 开关。 |
| `coding_agent/` | 45.2k | CLI/RPC/print 宿主和工具实现——引擎本身，不是叶子。 |
| `agent/`、`agent_session/` | 10.9k / 38.5k | `agent_session` 是 `impl AgentSession` 文件；`agent` 是 loop。两者都是引擎。 |
| `config/` | 9.7k | Settings schema/迁移是横切的，且已部分 gated。 |
| `checkpoints.rs`、`diagnostics.rs`、`cache_warmer.rs` | 1k / 663 / 272 | 小、深度内联进工具和 agent loop；feature 收益小且会分叉大量调用点。保留原地。 |
| `client/`、`server/`、`jobs.rs`、`shell_embed/` |  various | 已 feature-gated（`client`、`server`、`jobs`、`brush`）。 |

## 注册与门禁

新 crate 接入了上一次抽取建立的所有机制：

- `Cargo.toml` 的 `[workspace].members` + `[workspace.dependencies]`。
- `crates/pir-core/Cargo.toml`：`pir-session` 依赖；`session =
  ["pir-session/session"]`；`compaction = ["session"]`。
- `.github/workflows/release.yml` 的 `PUBLISH_ORDER`：`pir-session` 在
  `pir-ai-types` 之后、`pir-core` 之前。
- `scripts/feature_matrix.sh`：`SUPPORT_CRATES` += `pir-session`
  （`EXPECTED_SUPPORT_ROWS` 38 → 40，总数 135 → 136；96 个根包行 +
  40 个支持 crate 行）。
- `tests/suites/source_hygiene.rs` 和 `tests/unsafe_gate.rs`：两个门禁都会遍历新的源码根。
- `tests/unsafe_gate_allowlist.txt`：四个移动过的 unsafe 文件从
  `crates/pir-core/src/…` 重新键到 `crates/pir-session/src/…`
  （`file_identity.rs 4`、`process_probe.rs 9`、`session_manager/retention.rs 4`、
  `session_manager/tail_page.rs 1`）。`jobs.rs` 在 core 保留 7 块额度
  （supervisor 留在原地）。

## 验证

与 `pir-js-runtime` 那一轮对齐：

```bash
# 独立性（真正重要的门禁）
cargo tree -p pir-session | grep -c pir-core              # 0
cargo check -p pir-session --lib --no-default-features    # 仅内存
cargo check -p pir-session --lib                          # 完整 crate

# 两个受支持的 profile
cargo check -p pir-core --lib                             # default/full
cargo check -p pir-core --lib --no-default-features       # 最小 SDK

# 门禁
cargo test -p pir-sdk --test zz_merged_8 \
    version_consistency::extracted_crates_never_depend_on_the_engine -- --exact
# unsafe_gate + source_hygiene（zz_merged_2）
bash scripts/feature_matrix.sh
```

以上独立性与构建检查在本树全部通过。注意：工作开始时该 worktree 带有其他
重构未完成的改动（在 `pir-builtin-context-mode`、`pir-builtin-tool-search`、
`coding_agent/rpc.rs`、`plugins/tool_repair.rs`、`tool_selection.rs` 中）；
它们被最小修复以让编译器能到达本工作，应当与抽取分开单独提交。

## 后续：就地内聚清理

之后的一轮让结构更清晰，但不新增 crate、也不改变 feature 语义：

- `pir-core` 内部直接使用 `pir_ai_types`（hygiene 测试强制），本地的
  `now_ms` / 路径解析重复实现被移除。
- 压缩相关的 JSON wire 形状移入 `agent_session/compact_wire.rs`，让
  `impl AgentSession` 模块只负责 session 行为。
- `pir-js-runtime/src` 加入 source 与 unsafe 门禁；其 unsafe 清单由门禁自带
  的 helper 生成并经过审查。

剩余的 god 模块（`agent_session.rs` 的 `use super::*` 子模块和
`coding_agent/print.rs`）被刻意保留：安全拆分它们所需的逐文件 import 分析
远大于一次机械移动，且会在清理轮引入行为变化风险。这里记录它们，而不是
让它们看起来被遗漏。
