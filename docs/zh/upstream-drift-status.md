# 上游漂移状态 —— 审计至 pi v1.5.2

对照位于 `c:/wp/empty/pi` 的上游克隆，对移植版做静态代码审计。
两个基线：下面的逐提交分类覆盖
`HEAD = 38ff99177`（“fix(durable): continue runs after tool handoffs”，
2026-10-24，标签 `v1.4.0` + 62 个提交），后续一节携带
2026-11-15 对照 `v1.5.2`（`b4afdddf44e`，2026-11-10，641 个提交）的同步审计。
只读：每一行都是**从本树读取的代码证据**，不是测试运行。
此处没有任何内容替代 `cargo check`、测试套件、ConPTY 或发布门禁；
当前门禁证据见 [`../RESULTS.md`](../../RESULTS.md)，移植地图见
[`../MAPPING.md`](../../MAPPING.md)。

## 计数

| 范围 | 提交数 | Diff |
|---|---:|---|
| `3daa20280..38ff99177` —— 自记录基线以来的全部 | **184** | 597 个文件，+44,149 −13,594 |
| `3daa20280..2ec55d808` —— 2026-10-19 审计窗口 | 74 | （先前记录） |
| `2ec55d808..38ff99177` —— 该窗口之后的漂移 | **110** | — |
| `v1.4.0..38ff99177` —— v1.4.0 标签之后的漂移 | **62** | 266 个文件，+12,716 −3,052 |

`.migration-info` 中的基线（`commit=3daa20280`，2026-10-13）保持不变：
本文档刷新的是*漂移*记录，而非移植基线。
`v1.4.0` 是 `4a080252f`；`38ff99177` 是审计集的最后一个提交。

## 分类 —— `v1.4.0..HEAD` 的全部 62 个提交

| # | Commit | 变更 | 状态 | 证据 / 缺少什么 |
|---:|---|---|---|---|
| 1 | `38ff99177` | continue runs after tool handoffs | **Landed** | `durable/harness/generation.rs::finish_tool_round`：只有 `terminate` 选择最终边界；handoff reset 先被追加，每个非终端轮次在 handoff 的上下文中于 `postTools` 继续；回归测试在 `tests/suites/durable_generation.rs`。 |
| 2 | `6c2fd73b0` | deferred storage of throttled commits | **Landed** | `session/line.rs` 实现 `CommitPersistence::Deferred`/hold/flush（已存在，与早先审计相反）；`harness/generation.rs::commit_partial` 与 `harness/tool.rs` 的进度写入器现在传入 `CommitOptions::deferred()`，因此被限流的写入在内存中被采纳，并由下一次提交/close/截止时间存储。测试：`partial_throttle_commits_at_the_interval`。 |
| 3 | `d0aa218cb` | cheaper container copies in Delta's tracker / applyImmutable | N/A | chord tracker 未移植（被完整草稿 diff 取代，`durable/chord/mod.rs:1-20`）；`durable/chord/apply.rs` 按值接收 revision，没有可调的容器复制路径。 |
| 4 | `f321e5bdd` | docs(chord) delta README, appendText | N/A | 未移植 tracker 的文档；见第 3 行。 |
| 5 | `1de2d7ade` | Kimi K3.1 Pro treated as K3 family | **Landed** | `catalog/moonshotai.json:1` —— `kimi-k3.1-pro`/`-highspeed` 携带 K3 兼容性（`thinkingFormat:"openai"`、`supportsReasoningEffort:true`、`supportsMidConvoToolAdditions`），价格为 2/10 与 4/20；`catalog/kimi-coding.json:1` —— `k3.1-pro` 定价 2/10，具相同兼容性。 |
| 6 | `bdb151774` | PendingOps fuzz-test headroom | N/A | 仅测试，且 `PendingOps` 本身未移植。 |
| 7 | `d8d99950a` | PendingOps folding; Watch delivers once per busy period | N/A | chord `watch` 按决定不在范围内（`MAPPING.md:23`；`durable/chord/mod.rs:1-20`）。 |
| 8 | `1e42501bb` | keep `pi.live` cached in a cost test | N/A | 仅测试。 |
| 9 | `da412b039` | `appendText`; durable partial commits append | **Landed** | `durable/harness/partial_changes.rs` 移植 `PartialChanges`：text/thinking deltas 通过 `AssignPlan::Append` 提交，tool-call arguments 重放增量 `StreamingJsonMirror` 变更；`harness/json.rs` 增加了 assign plan。`pi.live` 草稿不再在每次 flush 时整体重新序列化。Chord `appendText` 为 N/A（第 3 行）；durable 部分已覆盖。 |
| 10 | `f715a15c1` | parse streamed tool-call arguments incrementally | **Landed** | `ai/api/anthropic.rs:2228`（按 `partial_json` delta 的 `parse_streaming_tool_arguments`）、`ai/api/openai/sse.rs:121,442`（`tool_call_delta` 上的增量 JSON reader）、`ai/api/bedrock.rs:1454`、`ai/api/mistral.rs:1131`。 |
| 11 | `136b87e8a` | changelog policy docs | N/A | 仅文档/流程。 |
| 12 | `acf83acfd` | restore changelog attributions | N/A | 仅文档。 |
| 13 | `e9c3ac9d9` | drop changelog author attribution | N/A | 仅文档。 |
| 14 | `a8fe8e0ad` | missing changelog entries | N/A | 仅文档。 |
| 15 | `1c8cb1781` | bound image line search by tallest image | **Landed** | Kitty 元数据 registry 移植上游 `kittyImageMetadata`/`maxKittyImageRows`：`register_kitty_image_metadata`（`tui/terminal_image.rs:585`，由 `:1141` 的 `render_image` 调用）、单调的 `get_max_kitty_image_rows`（`:608`，上游 `terminal-image.ts:367-370`）以及 registry 查找 `get_kitty_image_metadata`（`:684`）。滚动 painter 的向后搜索由 `get_max_kitty_image_rows()` 界住（`tui/core.rs:5174`，上游 `layout.ts:364` 的边界）。锁定：`tests/suites/tui_image_preview_units.rs::kitty_metadata_registry_evicts_the_oldest_entry_past_its_bound`（`:650`）与 `scrolled_painter_repaints_a_partially_scrolled_image_with_the_crop_controls`（`:804`）。 |
| 16 | `4464442f9` | crop boxed images scrolled above the viewport | **Landed** | `crop_kitty_image_line`（`tui/terminal_image.rs:806`）移植上游 `cropKittyImageLine`（`terminal-image.ts:471-483`），具精确 no-op 集、控制顺序（`y=`、`h=`、`r=` 在丢弃既有 `y`/`h`/`r` 后追加）与 source-rect 数学。接入 `render_scrolled` 的两个上游调用点：窗口内的底部裁剪（`tui/core.rs:5153-5166`，上游 `layout.ts:339-344`）与视口上方图像行在窗口顶部重绘（`:5173-5197`，上游 `layout.ts:359-378`）。精确字节锁定含上游 fixture `y=66,h=34,r=1` 与放置 `\x1b_Ga=p,q=2,C=1,c=3,i=42,y=66,h=34,r=1\x1b\\`：`tests/suites/tui_image_preview_units.rs:471,502`；painter 集成：`:804`（裁剪）、`:843`（完全可见 -> 字节一致）、`:881`（未注册 -> 不触碰）。 |
| 17 | `a7b94a03f` | preserve literal data in Gemini tool schemas | **Landed** | `ai/api/google/shared.rs:717`（六个名称映射，含 `dependencies`）、`:728`（十六个子 schema 关键字）、`:753-782`（只在带 schema 的位置重写）。 |
| 18 | `7314819f0` | send `const` as `enum` in Gemini tool schemas | **Landed** | `ai/api/google/shared.rs:692` 对 `parametersJsonSchema` 应用 `rewrite_const_as_enum`；`:775-782` 将字符串/数值 `const` 重写为单值 `enum`。 |
| 19 | `ed76cca69` | fork test asserts copied content | N/A | 仅测试（行为由第 20 行覆盖）。 |
| 20 | `8ddc44ec8` | write a forked session through one fd | **Landed** | `session_manager/mod.rs:3567-3585` 在内存中构建整个 fork 主体并通过单个句柄一次写入（临时文件、fsync、rename）—— 该提交移除的逐 entry 重开不可能发生。 |
| 21 | `f3fa8bd92` | do not count faux cache writes as input | N/A | pir 的 `src` 中没有 `faux` provider（只有 `tests/ai_shims.rs` 中的 JS shim 名称）；该计费路径不存在。 |
| 22 | `606af8662` | show model names in model selectors | **Landed** | `tui/selector.rs::get_distinct_model_name` 移植上游的词规则；`/model` 行只在信息有增益时追加 ` (name)`（`new_with_names`），`tui/terminal.rs` 中的 `/scoped-models` 行使用同一辅助函数。测试：`tests/tui_model_names.rs`。 |
| 23 | `5e106ab1c` | `NativeWatchable` | N/A | 移植版没有 watch 层（第 7、36、40 行）。 |
| 24 | `3953e9ef4` | todo example returns undefined on validation errors | N/A | 上游以 `packages/coding-agent/examples/extensions/todo.ts` 提供；此处的 `examples/` 只含 Rust SDK 示例。 |
| 25 | `c55972086` | changelog entry | N/A | 仅文档。 |
| 26 | `c8ec752cf` | skip fd/rg downloads on unsupported architectures | N/A | pir 用 `ignore`/`grep-*` crates 在进程内搜索（`coding_agent/tools/grep.rs:1-6`），从不下载 `fd`/`rg` 二进制。 |
| 27 | `ff6896471` | iTerm2 word characters for double-click selection | **Landed** | `tui/altscreen_search.rs:121` —— `WORD_SELECTION_JOINERS = ["/","-","+","\\","~","_","."]`，由 `word_selection_columns` 使用（`:3354-3365`）。 |
| 28 | `bc73eb8b1` | remove stale Rex comment | N/A | 图像模块中的注释移除。 |
| 29 | `ede2c9b46` | docs + `--help` text fixes | N/A | Node CLI 的文档/`--help` 文案；pir 文档化自己的 `--export <file> [output]`（`coding_agent/cli.rs:654`）。 |
| 30 | `36be9c612` | decode `pi.exec` output across UTF-8 chunk boundaries | N/A | 仅 Node 的缺陷。pir 捕获原始字节并在末尾一次解码（`extensions/runtime/exec.rs:161-176`），因此被拆分的码点不会替换为 U+FFFD。 |
| 31 | `8a2ebd385` | stop nested blockquote rendering growing exponentially | **Landed** | `tui/markdown/render.rs` —— 两个引用渲染器（`render_block_range` 与 `render_markdown_block_one`）现在采用上游的 `width < 3` 分支：子项在当前宽度渲染，无边框也无重排，因此嵌套不可能每层三倍增长。宽度 `>= 3` 直接使用 `width - 2`（无 `.max(1)` 钳制）。 |
| 32 | `6dfb54678` | start when a configured package fails to install | **Landed** | `coding_agent/package_manager.rs:2992-2996` —— 安装错误记录进 `failures`，该包被跳过，启动继续；`:2507` 改为警告而非失败。 |
| 33 | `9ffd27cfa` | accept only http/https OAuth URLs | **Landed** | `mcp/oauth.rs` —— `safe_url` 只接受 `http`/`https`（上游 `oauth/types.ts:126-134`），因此 `issuer`、`authorization_endpoint`、`token_endpoint` 与 `registration_endpoint` 都在 URL 处理器看到之前被校验；`authorization_servers` 条目走同一辅助函数，而非裸 `Url::parse`。 |
| 34 | `e3bc05e87` | fixed low top-level effort with Anthropic per-message effort | **Landed** | `ai/api/anthropic.rs:1173` —— `ANTHROPIC_MANAGED_EFFORT = "low"`，常量上附有上游理由（组织会限制 effort 并拒绝更高值）；尾部标记重放同一常量。`tests/suites/ai_adapters_w11.rs`、`tests/suites/ai_adapter_fixes.rs` 断言 `"low"`。 |
| 35 | `3141dfdcf` | merge commit (watchable) | N/A | 仅合并；两侧在第 36 与 37 行分类。 |
| 36 | `a2fd25f56` | `Watchable` | N/A | chord watch 不在范围内（`MAPPING.md:23`）。 |
| 37 | `a1836b06c` | npm 12 `pack --json` in preview-packages | N/A | 发布脚本（`scripts/preview-packages.mjs`）；此处无对应物。 |
| 38 | `14c811841` | `responseModel` on pi-messages terminal events | **Landed** | `ai/types/messages.rs:477-481`（`responseModel` 字段）；在 `agent/agent_loop.rs:4499-4531`、`extensions/runtime/dispatch.rs:400-437`、`protocol/schemas/types.rs:201` 传播。 |
| 39 | `906e1302f` | Bun 1.4.4 for standalone binaries | N/A | 仅 CI workflow。 |
| 40 | `42cb822f1` | shared watch-handle implementation | N/A | chord watch 不在范围内（第 7、36 行）。 |
| 41 | `936e5f40a` | drop `autoevals` dependency | N/A | `packages/evals` 未移植。 |
| 42 | `8c03fef4d` | rank contiguous fuzzy matches; search session fields separately | **Landed** | Session 搜索：分层字段加连续出现评分（`session_manager/search.rs:1117-1118`、`:1296-1390`）。共享 selector 评分器：`tui/fuzzy.rs` 现为 `score_positions` + 贪心对齐 + “对每个连续出现评分，保留最佳”（上游 `fuzzy.ts:88-115`），因此 `/model`、自动补全与设置搜索共享该排名。 |
| 43 | `90d5cf784` | shorter device-code guidance | N/A | 仅文档。 |
| 44 | `7151099d0` | confirm device-code browser and clipboard actions | **Landed** | `ai/auth/interaction.rs` 的 `AuthEvent::DeviceCode` 携带 `open_browser_on_confirm`/`copy_code_on_confirm`（所有 provider 流程已更新；JS stream 解析两者）；`tui/command_dialogs.rs::AuthSelector` 显示 Enter 提示并执行一次性剪贴板/浏览器动作（仅 http/https，失败非致命）。测试：`tests/tui_commands_parity.rs::auth_selector_device_code_confirm_is_one_shot_and_optional`。 |
| 45 | `c60de42e9` | preserve `pi.exec` spawn errors | **Landed** | `extensions/runtime/exec.rs:230-240` 返回 `stderr: "failed to spawn `<cmd>`: <err>"` 与 `code: 1`，而非空 stderr。 |
| 46 | `1c720d285` | HTML export deeper than the call stack | N/A | `template.js` 中的 Node 调用栈产物；pir 用 Rust 渲染导出（`coding_agent/export_html.rs`），无递归 JS 树遍历。 |
| 47 | `64627838b` | `messageId` + `timestamp` in markdown transformer context | **Landed** | `plugins/services/mod.rs::MarkdownTransformContext` 携带 type/streaming/width/message id/timestamp；`MarkdownTransformer::transform_with_context` 与 `RendererService::transform_markdown_with_context` 将其承接给原生 transformer，TUI 的 `RendererRequest.options` 为 JS 链添加 `messageId`/`timestamp`。测试：`tests/plugin_renderer_completion.rs::native_markdown_transformer_receives_the_persisted_message_context`。 |
| 48 | `9359adf0c` | render system messages in HTML export | **Landed** | `coding_agent/export_html.rs` 现在将首个 system message 渲染为 `System Prompt` + `Available Tools`，后续渲染为 `System Prompt Update` 并具名 section/tool 变更（`system_message_text`、`system_message_update_text`、`describe_system_update`、`is_leading_system_entry`）；system entries 使用新的 `.system-entry` CSS。测试：`tests/suites/export_html.rs::export_renders_leading_system_prompt_and_later_system_updates`。 |
| 49 | `27cc6bfc0` | stop macOS shell groups before killing them | **Landed** | `coding_agent/tools/bash.rs`（unix tree-kill）—— `#[cfg(target_os = "macos")] killpg(SIGSTOP)` 在 `killpg(SIGKILL)` 之前，尽力而为，附上游竞争说明（`shell.ts:239-251`）；Linux 保留直接 kill（`tasklist_lock`）。 |
| 50 | `74f468640` | trust bot in PR gate | N/A | CI 配置。 |
| 51 | `be14d9732` | open a Harness read-only | **Landed** | `HarnessOptions.read_only` / `SessionOptions.read_only` / 调度器只读打开：`open` 将运行中任务作为已提交加载且不计数重启，`resume()` 返回 `ReadOnlySession`，带写入的提交在存储前被拒绝（空提交成功），且 `wake()` 始终不活跃。测试：`tests/suites/durable_harness.rs::read_only_open_keeps_a_running_task_and_refuses_writes`。 |
| 52 | `476a303c1` | drop `min-release-age` from managed `npm ci` | N/A | Node 包管理器的 npm 调用细节。 |
| 53 | `ac80dd88f` | approve contributors | N/A | 仓库元数据。 |
| 54 | `b9fb2b854` | renumber durable docs examples | N/A | `packages/durable` 的文档/示例。 |
| 55 | `92ab53602` | adopt callback inside the commit; watch types; explicit retirement | **Landed（原生等价）** | Rust 内核有一个串行写入器：`session/line.rs::run_commit` 在 `Storage::commit` 返回之后、下一条 line 命令开始之前调用 `adopt`，因此后续提交无法观察到未采纳的批次或对其操作（等价于回调契约；记录在 `assemble.rs`）。Watch 退役是显式的：`session/observation.rs` 有 `WatchEnd::{Retired, SessionClosed, …}` 与 `advance_retirement`/`retirement_operations`；`DocumentWatch` 是原生 `WatchHandle` 对应物。 |
| 56 | `3bc6eebac` | hold Anthropic system updates past dropped assistant messages | **Landed** | `ai/api/anthropic.rs:1692-1694` —— 被暂存的更新只有在助手消息转换为 blocks 后才 flush，因此空/被丢弃的助手消息无法在 user message 前留下更新。 |
| 57 | `db774055e` | preview packages setup | N/A | 仅 CI/脚本。 |
| 58 | `2685de7a1` | dependency security updates | N/A | 仅 `package.json`/`package-lock`。 |
| 59 | `cae8d69e5` | OpenRouter-reported total cost | **Landed** | `ai/util.rs:445-484`（`apply_openrouter_reported_cost`，设置 `totalFromProvider`），接入 `ai/api/openai/sse.rs:915-917` 与 `ai/api/anthropic.rs:2350-2351`；`ai/provider.rs:3605-3615` 从不覆盖 provider 计费总额。 |
| 60 | `5884ee681` | `/ir` imports a session from a `.jsonl` URL | N/A | 该提交只触及 `.pi/extensions/import-repro.ts`，一个项目本地用户扩展脚本；它不属于移植表面。 |
| 61 | `7c22a93d0` | `totalFromProvider` flag on usage cost | **Landed** | `ai/types/stream.rs:27-53`（`totalFromProvider` serde 字段、`is_provider_billed`），在 `ai/util.rs:445-484`、`ai/classify.rs:254`、`ai/images.rs:443` 设置；在 `ai/provider.rs:3605-3615` 被遵循。 |
| 62 | `58c0b02ce` | `[Unreleased]` changelog sections | N/A | 仅文档。 |

总计：**28 Landed（27 直接 + 1 原生等价）、0 Partial、0 Open、34 N/A**。

## Open 与 Partial 项

没有剩余。第 **15** 与 **16** 行（全屏 Kitty/iTerm2 裁剪/重发，
上游 `4464442f9`+`1c8cb1781`）已落地：元数据 registry 与
`crop_kitty_image_line` 位于 `tui/terminal_image.rs`，滚动 painter
在 `tui/core.rs::render_scrolled` 的两个上游调用点裁剪；
`y=66,h=34,r=1` fixture 字节与滚动重绘锁定在
`tests/suites/tui_image_preview_units.rs` —— 见各行证据。最后一轮
关闭了其他九个先前 Open/Partial 行（1、2、9、22、44、47、48、
51、55）；证据在各行中。早先的 110 提交窗口已完全
覆盖：23 项抽查加下面 16 个先前未检查的提交均已
分类，且 `/tree` 分支装载恢复落地后 `bd3c9b823` 已完成。

## `2ec55d808..v1.4.0` 中的抽查（110 提交）

已检查（110 中的 23 个），均用同一方法：

| Commit | 变更 | 结论 | 证据 |
|---|---|---|---|
| `7f225f25d` | image input for System One classifiers | Landed | `ai/classify/system_one.rs:166-230`（`SystemOneImageInput::{Assets,Images,StateImageUrls}`、逐服务 `add_images`、4 图上限） |
| `02726086d` | recovery omits truncated call's tool results | Landed | `agent_session/prompt_loop.rs:322-345` 的 `trailing_attempt_ordinals` 将尾部助手与其调用的 tool results 配对（#11227 形态），`:361-400` 为整对持久化 `replacement: null` context edits；调用点 `:2573`、`:2778`。 |
| `8c4e87389` | grep ignores ripgrep config | N/A | 进程内引擎，无 spawn 的 `rg`（`tools/grep.rs:1-6`） |
| `bd3c9b823` | activate extension tools registered after the loadout | Landed | Resume：`agent_session/tools.rs::restore_recorded_active_tools` 取插件 registry 的 `(name, defaultActive, activatesOnRegistration)` 条目，激活未提及的默认激活 extension 工具，并保持分支移除的工具不活跃。`/tree`：`AgentSession::restore_branch_active_tools` 重放目标分支的 system 声明，并将分支装载安装为 active-tools 覆盖。测试：`resume_activates_unmentioned_extension_tools`、`tree_navigation_restores_the_target_branch_loadout`。 |
| `04a93bad8` / `adc5fa9f8` | client identity / attribution in pi-ai | Landed | `ai/provider.rs:3004-3024`（`default_attribution_headers`）、`:1914-1917` |
| `adfc14461` | `/compact` instructions on split-turn prefix | Landed | `compaction/branch_summarization.rs:343-412` |
| `612a172e6` | escape regex metacharacters in fd queries | N/A | pir 用自己的扫描器匹配，无 JS 正则（`tui/altscreen_search.rs:625-628`） |
| `6e491cfa9` | retryable status codes as standalone numbers | Landed | `ai/util.rs:318-345`（ASCII lookaround 等价物） |
| `29057ece3` | retry Codex stream disconnects | Landed | `ai/util.rs:296-299` |
| `cedefc532` | ChatGPT Business workspace usage limit | Landed | `ai/util.rs:205-217` |
| `bdd9f0399` | `mcp.json` with a UTF-8 BOM | Landed | `config/mcp.rs:479` |
| `22dc6c26f` | expose `@earendil-works/pi-ai/models` to extensions | Landed | `extensions/api/shims.rs:187` |
| `885a564b3` | queue codemode scripts at the worker limit | Landed | `plugins/codemode_worker.rs:1249-1362`（带排队的 semaphore 接纳） |
| `38847563f` | stack concurrent extension dialogs | Landed | `tui/terminal.rs:2163,2340-2366`（FIFO `dialog_queue` 提升） |
| `9df819de3` | restore terminal modes on exit without `stop()` | Landed | `tui/terminal.rs:20972`（`TerminalRestoreGuard`） |
| `2ed3118b0` | unclosed display math swallowing tables | Landed | `tui/markdown/latex_scan.rs:193-240` |
| `396ecd7b8` | Kitty images for Rex | Landed | `tui/terminal_image.rs::detect_from_environment` 在外层终端检查之前有 Rex 分支：Kitty images、truecolor、hyperlinks；测试 `tests/tui_drift_w1.rs::d21_rex_reports_kitty_images_and_hyperlinks` |
| `0ed1b0431` | detect Rex for OSC 8 hyperlinks | Landed | 同一 Rex 分支启用 hyperlinks；`PI_HYPERLINKS` 覆盖仍然优先 |
| `26293e74f` | CJK emphasis in HTML export | N/A | 上游修复在基于 `marked` 的模板中；pir 自己转换 markdown（`coding_agent/export_html.rs`） |
| `b2d0da6fe` | CJK emphasis next to punctuation | N/A | 上游添加 `marked-cjk-friendly` 的 `emStrong` tokenizer；pir 的内联解析器直接扫描 `**` 定界符（`tui/markdown/inline.rs`） |
| `fbc456d82` | xhigh thinking for Grok 4.3/4.5 | N/A | 仅为测试期望 |
| `73f8de80b` | recover from Copilot request-size overflow | Landed | `ai/util.rs:52,83` 与 `ai/api/mod.rs:530-541`（任何 HTTP 413 都是 overflow） |
| `d2e7d8b7c` | add MiniMax-M3.1-Flash | Landed | `catalog/minimax.json`（存在 `MiniMax-M3.1-Flash`） |
| `5c1736f82` | `checkpointWhen` required on document definitions | Landed | `durable/documents.rs` 取必需的 `DocCheckpointWhen`（无 `Option`）；`DocCheckpointWhen::never()`/`always()` 是显式策略，每个内置/测试调用点都提供一个。测试：`durable_definitions::checkpoint_when_is_required_and_never_is_explicit`、`durable_publication::an_explicit_never_policy_keeps_the_edit_a_delta`、`a_true_policy_upgrades_the_edit_to_a_base` |

已检查（16 个先前未检查的提交）：

| Commit(s) | 主题 | 结论 | 证据 |
|---|---|---|---|
| `16f5f0af4` | IndexedDbStorage | N/A | 仅浏览器存储后端；pir 是原生 Rust 二进制，无 IndexedDB 表面。 |
| `4759f09fb` / `89e309581` / `4c25119f5` / `cae9fd28a` | SQLite WAL replication + revert | N/A | 上游添加后又回退了该 replication 栈；HEAD 不携带 replication。 |
| `48c8f3228` | Replicated SQLite connection wrapper | N/A | Chord 的 replication 表面未移植；pir 的 SQLite 存储按设计仅本地。 |
| `d9025a5f5` | Shared TelemetryStore + trace renderer + SQLite store | Partial | `crates/pir-telemetry/src/store.rs` 与 `crates/pir-telemetry/src/render.rs` 提供 `TelemetryStore`/`MemoryTelemetryStore`/`render_trace`（telemetry 是独立的已发布 crate；`pir-core` 再导出它）；chord 特定的 SQLite telemetry 适配器为 N/A（无 chord sqlite）。 |
| `e5fe9777b` | Drop models retired upstream | Landed（默认） | `ai/providers/resolution.rs` 中 `github-copilot` 的默认值现为 `gpt-6.1-sol`（原 `gpt-5.4`）；冻结的 43-provider 目录仍是固定快照，而非实时 models.dev 镜像。 |
| `fdce48eb4` | Drop Codex models rejected for ChatGPT accounts | N/A | 目录/模型数据快照决策；移植版没有 Codex 账户门控的生命周期。 |
| `530015d93` | Only announced removals list as unavailable | N/A（由适配器覆盖） | pir 的 `resolve_transcript` 只有 mid-convo-system-messages 开关；Responses 适配器在渲染移除通知时于 `openai_responses/shared.rs` 跟踪 `unavailable_tools`。 |
| `caa6967b6` | Keep prompt cache across tool changes on Responses | Landed 等价 | `ResponsesToolSupport::Additions` + `append_system_tool_additions` 复用确定性的 `pi_tool_load_*` 调用，而非重新声明工具。 |
| `61060ddf8` | Resolve Windows shells from installation directories | Landed | `tools/powershell.rs::resolve_powershell_executable` 现在在 PATH 之后检查 `%ProgramFiles%\PowerShell\7` 与 `%SystemRoot%\System32\WindowsPowerShell\v1.0`。 |
| `28bea006b` | Accept Windows Store shell aliases | Landed | `tools/bash.rs::shell_path_exists` 在 Windows 上使用 `GetFileAttributesW`（`access(F_OK)` 等价物），bash 与 PowerShell 解析器都使用它；可运行的 Store 别名不再因基于 stat 的检查失败。 |
| `ea25697e9` | Managed install marker with UTF-8 BOM | N/A | Node 的托管安装 marker/自更新流程未移植。 |
| `f8ab362cc` | Clipboard helpers out of pi's process group | Landed | `tui/clipboard.rs::run_clipboard_command` 在 Unix 上设置 `process_group(0)`，因此 Ctrl+Z 无法挂起剪贴板守护进程。 |
| `e28e70804` | ignore `.pi/settings.json` | N/A | 仓库元数据。 |

## 方法

1. 在上游克隆 `c:/wp/empty/pi` 中，`git log`/`git show` 枚举了
   三个范围，并对每个提交列出其消息**与**文件列表 ——
   文件列表决定该变更在此处是否可能有对应物
   （`scripts/*.mjs`、`package-lock.json`、CI workflows、`packages/evals`、
   `packages/chord/watch.ts`、`.pi/extensions/*` 按构造即为 N/A）。
2. 对每个非显然的行，在 `src/` 中 grep 的是*行为*而非提交标题：
   `append_text`/`appendText`、`Watchable`/`NativeWatchable`、
   `PendingOps`、`total_from_provider`、`response_model`、`read_only`、
   `rewrite_const_as_enum`、`parse_streaming_tool_arguments`、
   `WORD_SELECTION_JOINERS`、`safe_url`、`ANTHROPIC_MANAGED_EFFORT`、
   `checkpoint_when`、`dialog_queue`、`MAX_CONCURRENT_LIVE_WORKERS`、
   `contains_retryable_status_code`、`default_attribution_headers`，以及
   各自目录 JSON 条目。
3. grep 命中处，读取定义与至少一个调用点并
   以 `file:line` 引用；未命中处，读取最近的相关代码以
   区分 *Open*（表面存在而变更缺失）与 *N/A*
   （该表面在此架构中不存在）。
4. **各行是静态代码证据，不是测试运行。** 本次审计未执行任何编译器、测试套件、
   ConPTY、soak、A/B 或发布门禁；一行 `Landed` 表示代码存在且
   读起来像上游变更，并不表示它通过了任何门禁。门禁证据见
   [`../RESULTS.md`](../../RESULTS.md)。
5. 刻意未覆盖：本次审计未修改 `src/` 与 `tests/`，也未尝试解决
   开放项 —— 它们记录在此，以便下一轮同步可基于证据划定范围。

## 2026-11-03 实现轮（代码验证）

早先审计的九个 Open/Partial 行已对照本树重新检查并
关闭：handoff 延续、延迟限流提交、部分 text/tool-arg
追加、模型名后缀、device-code 确认、markdown-transformer
上下文、HTML system-message 导出、只读 Harness 打开，以及采纳
顺序。两行是**过期**的：延迟提交 API（`Session::commit_with_options`、
`CommitPersistence::Deferred`、holds/flush）已存在于 `session/line.rs`，
watch 退役也已存在（`session/observation.rs::{WatchEnd, advance_retirement}`），
因此这些行基于代码证据被重新分类，而非重新实现。

后续（2026-11-04）：`bd3c9b823` 的 `/tree` 分支装载重算
已落地（`AgentSession::restore_branch_active_tools`；测试
`tree_navigation_restores_the_target_branch_loadout`），且 110 提交窗口中 16 个先前
未检查的提交在上表中分类；`28bea006b` 现在使用 `access(F_OK)` 等价的
属性检查。110 提交窗口中没有剩余开放项；上面第 15/16 行（Kitty 裁剪）现在也
**Landed**，因此 `v1.4.0..HEAD` 窗口携带 **0 Open** 行。本轮的
门禁：完整 `test_fast.ps1`
**6774 passed / 0 real failures**（2 个负载不稳套件在串行
重试时通过）、`g_durable` 747/747、`g_ai` 763/763、`g_tui` 777/777、
`d32_resume_active_tools` 11/11、`cargo clippy --all-targets --all-features
--locked -- -D warnings` EXIT 0、`cargo fmt --all -- --check` EXIT 0。

## 2026-11-15 v1.5.2 同步审计

上游从已审计的 `38ff99177`（2026-10-24，`v1.4.0+62`）移动到
`v1.5.2`（`b4afdddf44e`，2026-11-10）：**641 提交 / 3,116 文件 / +472,293
−37,474**。该范围大部分是范围外的平台工作（Chord、
views/settings UI、evals、文档、发布管线）；**130 个非合并提交
触及移植的源表面**（`packages/coding-agent/src` 或
`packages/ai/src`）。这 130 个中的每一个都在下面基于提交
diff 与当前树分类。

| 结论 | 提交数 |
|---|---:|
| Landed | 12 |
| Partial | 22 |
| Open | 54 |
| N/A（文档/测试/仅 Node/范围外特性） | 40 |
| Unverified | 2 |
| **总计** | **130** |

带 `file:line` 证据的完整逐提交表已写入
`.play/evidence/upstream-v152/audit-half1.md` 与 `audit-half2.md` —— 本地
工作证据，**未在仓库中跟踪**（`.play/` 被 gitignore），因此上表中的计数是
持久记录。12/22/2 个 landed-or-partial 项在下面的“Landed since the audit”
段落中概述。

**审计后已落地（2026-11-16）**，每个都带回归测试：
LiteLLM `context window exceeded` overflow，Zhipu 1308 不可重试与
回复中途流被截断的重试模式（#11494/#11572/#11885）；project-trust
“do not trust”优先级（#10947）；OpenRouter max-token 输入余量（#11712）；
grep lone-CR 对齐（#11465）；hidden-thinking 空标签（#11470）；更小的
PNG/JPEG 选择（#11577）；npm `realpath` 前缀（#11396）；包含 `/` 的 provider id
（#11397）；同集合重新应用时的 active-tool 顺序（#11495）；
branch-summary thinking level 与实时 thinking-level 记录
（#11482/#11888）；默认模型映射刷新（#11467）；cache-warming
`idle` 默认值；`CLAUDE_CODE_VERSION` 提升；OpenCode 端点目录
（#11434）；Copilot 分类器（#11679）；Codex 显示名（#36142c1c）；
`qwen-token-plan-individual-cn` provider；npm `--no-audit --no-fund` 与
未变更版本警告（#11469/#11571）；提示模板撇号与
转义引号（#11873）；tool-search 名称优先排名（#11331）；`pi.exec`
`maxBuffer`/`truncated`（#11546）；MCP `login`/`logout` 的 `-l` 带名称
建议（上游 `be15fe3c1`）；`requiresNonNullAssistantContent`
（#8118）；`promptCacheKeyMode`（#9442）；来自
引擎的 grep context/limit 语义（#11705）；branch-summary 上下文编辑（#11680）；tool-search 字段
加权与覆盖排名（#11625/#11632）；WSL helper cwd 与
外部编辑器失败报告（#11627）；已删除 cwd 的启动
诊断（#11511）；OpenAI Responses 的 `session-id` 头（#11793）；跨路径别名的
规范 `auth.json` 锁（#11787）；Dart/Nix/Groovy
语法高亮（#11790）；MCP `authProvider` 报告加上对
`auth.provider` 服务器的 provider 登录重定向（#11791）；
`requiresToolsWithToolHistory` 与省略的空 `tools` 数组
（#11891）；Windows PowerShell 5.1 原生退出码后缀（#11964）；
保留最深原因的传输错误（#11783）；单行编辑 diff 中保留的
共享缩进（#9274）；自定义 find
后端的 `limit + 1` 证明（#11747）；case-folded 的 Windows 资源、包
与 project-trust 路径键（#11588）；tool search 中的本地 `$ref` 跟随
（#11850）；refresh-only MCP 刷新防护加登录时存储客户端
刷新（#11743）；非严格 Anthropic schema 中的根 `$defs`/`definitions`
（#9557）；两个 tool-search tokenizer 中的 Unicode 分词（#11037）；
以及仅 web URL 的 OAuth 打开加 CLI/TUI 登录显示与 Radius 端点中的
控制字符剥离（#11849）；SDK 运行时释放
在 extension 关闭前 abort 并结算在途 run（#9126）；
以及自动补全与 `/settings` 中的 PageUp/PageDown（#7629）；以及宿主解析的
`keyText`/`keyHint` 提示注入 extension tool/message/entry 渲染
上下文（#11630）。

**剩余工作。** 在 2026-11-16 批次与 2026-11-17 TUI 工作之后，
仍剩三个桶（逐项落地记录在 `CHANGELOG.md`；A/B 数字与
原始数据路径在 [`../RESULTS.md`](../../RESULTS.md)）。

*Wave B —— 中等，每项需要一次小型设计轮*（上游引用在
审计表中）：

1. 缺失 session cwd 时的 fork 选项（#11060，`4ea88379`）：将
   TUI/启动提示扩展为 Continue/Fork/Cancel，以当前
   cwd 与父 session id 写入 fork，并在 cwd 检查之前修复 `/import` 复制。
2. Prompt/tree 导航重叠（#9154）：跨输入钩子/auth 检查预留一个
   提示预检计数，使 `navigate_tree` 在提示处于
   提交与 `_startRun` 之间时拒绝。
3. `pi auth login/logout` 标志（#11823）：`--no-browser`、`--api-key`，以及
   Radius MCP 凭据钩子。
4. 包更新版本摘要（#53/#54）：记录逐源变更前后
   版本，并只在真实检查后才声称“已是最新”。
5. 排队的 steer/follow-up 图像规范化（#11862）：在投递时
   调整大小，而不仅在空闲提示路径上。
6. 严格工具拒绝记忆（#11860）：按 session 记住严格模式
   拒绝，而不是盲目重试。
7. shell 退出后的 bash 超时（#11613）：当管道保持打开时，在
   超时消息中报告 shell 退出码；Windows 需要设计决策，因为
   reader-grace 循环已在截止时间前返回。

*Wave C —— 推迟的特性族*（不是 parity bug；它们需要自己的
设计与数据刷新）：Anthropic message threads、Bedrock strict-tool
fallback、pi-schema 强制/校验超集、extension 包
changelog UI、MCP client-ID 元数据 `auto`、临时 npm/git 源作用域、
edit-splice 引擎，以及 views/settings/Chord 族。


**2026-11-23 关闭**：Markdown-transformer 消息表面（#11756，
`registerMarkdownTransformer(fn, { messageTypes })`）与 `ctx.ui.custom()`
阻塞的程序状态（#11851/#11471，两种组件形式，隐藏时保留）。
同一轮添加了 `ctx.sessionManager.getSessionDir()`。

两行是 **Unverified**（`b2cb6292` 退出时凭据写入结算、
`80d4d3c8` 重载时覆盖层重置）：它们的表面在 Rust
架构中不存在，或仅凭代码无法确立。没有一行未分类。
