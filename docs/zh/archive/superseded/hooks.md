# Hook 覆盖：上游 pi → pir（原生 + JS 两面）

pi 的 extension hook 接口面（上游 `types.d.ts`：`ExtensionEvent`、
`ExtensionAPI.on`、`ExtensionUIContext`）的覆盖矩阵，对照 pir 的派发点审计；emit 站点的
`file:line` 引用仅供参考，会漂移。`tests/hook_coverage.rs` 会把标记块
与 `crates/pir-core/src/plugins/coverage.rs` 对比，并静态检查每个已接线名称的 emit 站点。

有两个面接收 hook：**JS**（通过 `ExtensionHandle::emit` / `dispatch_hosted_event` 的 `pi.on`）和
**原生**（通过 `AgentPlugin::on_event`、经由 `PluginHost::emit` 的 Rust/内联插件——有序，
JS adapter 只出现一次——或在 JS 拥有自己的生命周期的场合用 `emit_native`）。每个面的投递都是有序的：
直接派发 JS 的站点对 Rust 半边使用 `emit_native`；否则 `emit` 会把 JS
adapter 作为一个有序插件包含进来。exactly-once 仅对同时拥有两面的直接生命周期路径成立
（`agent_settled` / `entry_appended` / `session_info_changed`，以及每个对话框的 `ui_prompt_*`）；
`SessionEvent` 和 `message_update` 使用每个面的有界队列（溢出或派发失败时为 best-effort/at-most-once）。

### 投递限制

- `SessionEvent` 桥：每个 session 一个有序队列（64 条；溢出时丢弃最新的，
  派发上限 10 s）。桥事件（`queue_update`、`compaction_start`/`compaction_end`、
  `auto_retry_*`、`bash_execution_update`、`background_tool_end`）在每个面上都是 at-most-once。
- `message_update`：每个面有独立的有界队列（16 个 delta）；两者都会在 `message_end` 前按
  流顺序排空，但派发失败会被记入日志并跳过（不声称跨面 exactly-once）。
- `ui_prompt_start` / `ui_prompt_end` 是按面的：原生对话框只发给原生插件，
  JS 对话框只发给 JS handler；每对在每个对话框所归属的面上各出现一次。
- 其他多面事件在每次 emit 调用中每个面投递一次，除非 handler 失败或
  宿主在派发中途拆除。

## 事件矩阵

能力缩写：**O** 观察，**M** 就地修改 payload，**T** 转换宿主应用的
结果，**B** 阻止/取消，**R** 替换 provider 请求/响应 payload。

| 事件 | JS 面 | 原生面 | Emit 站点（file:line） | 能力 | 状态 |
|---|---|---|---|---|---|
| `project_trust` | runtime loader，pre-host | `emit_native` | `agent_session/runtime_loader.rs:953` (JS), `:973` (native); `agent_session/build.rs:62` | O | 已接线（原生补充；宿主拥有 trust；最终加载不派发） |
| `resources_discover` | `plugins.emit` | `plugins.emit` | `agent_session/session_ctx.rs:332`; print `coding_agent/print.rs:3026` | O（收集路径） | 已接线 |
| `session_start` | `plugins.emit` | `plugins.emit` | `agent_session/prompt_loop.rs:978`, `session_store.rs:949`; native reload `session_commands.rs:1092`; print `coding_agent/print.rs:553`, `:2851` | O | 已接线（原因 `startup`/`new`/`resume`/`fork`/`reload`；见偏差） |
| `session_info_changed` | `plugins.emit` | `plugins.emit` | `agent_session/transcript.rs:143` | O | 已接线 |
| `session_before_switch` | `plugins.emit` | `plugins.emit` | `agent_session/session_store.rs:192` | B | 已接线（按操作给出原因 `new`/`resume`，包括父级关联的 switch 目标；fork 改为经由 `session_before_fork` 路由；见偏差） |
| `session_before_fork` | `plugins.emit` | `plugins.emit` | `agent_session/session_store.rs:158`（clone / 在当前点 fork：`entryId` = 当前 leaf，`position: "at"`），`:893`（entry fork） | B | 已接线 |
| `session_before_compact` | `plugins.emit` | `plugins.emit` | `agent_session/compact.rs:398`, `:851`, `:1752`; print `coding_agent/print.rs:5581`, `:5732` | B, T (compaction) | 已接线（两面都可取消/替换；print：仅阈值） |
| `session_compact` | `plugins.emit` | `plugins.emit` | `agent_session/compact.rs:545`, `:1072`, `:1272`; `prompt_loop.rs:2474`; print `coding_agent/print.rs:5093`, `:5462` | O | 已接线 |
| `session_compact_failed` | `plugins.emit` | `plugins.emit` | `agent_session/compact.rs:876`, `:919`, `:1138`, `:1322`; `notifications.rs:646`; print `coding_agent/print.rs:4827`, `:4857` | O | 已接线 |
| `session_shutdown` | actor mailbox 关闭 / reload（`extensions/handle/actor.rs:450`, `:672`） | 对 quit/reload 用 `emit_native`；对替换用两面 | `plugins/host.rs:3138`（`emit_session_shutdown` → `self.emit`，两面；替换调用方 `agent_session/session_store.rs:180`/`:215`）；`plugins/host.rs:3065`（`emit_native_session_shutdown`，reload `:3203`，quit `:3247`） | O | 已接线（替换会以操作原因 `new`/`resume`/`fork` 看到两面；quit/reload 仅原生；JS actor 关闭自己的生命周期，绝不重复 emit） |
| `session_before_tree` | `plugins.emit` | `plugins.emit` | `agent_session/session_store.rs:509`（只读收集之后，summarize/leaf 移动之前） | B, M, T（取消；instructions/summary/label 覆盖） | 已接线 |
| `session_tree` | `emit_read_only_json` | `emit_read_only_json` | `agent_session/session_store.rs:793`（仅 navigateTree；存储替换不 emit——PIR-BIN-049） | O | 已接线 |
| `context` | runtime emit | `emit_native` | `agent/agent_loop.rs:286`（原生于 `:281`） | T（替换 messages） | 已接线（原生修改 + JS 返回值；JS 返回值优先） |
| `context_with_system` | runtime emit | `emit_native` | `agent/agent_loop.rs:380`（原生于 `:375`） | T（messages + system prompt） | 已接线（原生修改 + JS 返回值；JS 返回值优先） |
| `cache_warming_decision` | `plugins.emit` | `plugins.emit` | `agent_session/cache_warm.rs:70` | T | 已接线 |
| `before_provider_request` | `plugins.emit` | `plugins.emit` | `agent_session/stream.rs:208`; print `coding_agent/print.rs:185` | R | 已接线（返回的 payload 替换） |
| `before_provider_headers` | `plugins.emit` | `plugins.emit` | `agent_session/stream.rs:276`; print `coding_agent/print.rs:219` | M | 已接线，每次 provider 请求（prompt、compaction/branch summary、print）在添加认证头之前 |
| `after_provider_response` | `plugins.emit` | `plugins.emit` | `agent_session/stream.rs:249`; print `print.rs:212` | O | 已接线 |
| `provider_stream_event` | `plugins.emit` | `plugins.emit` | `agent_session/stream.rs:847`; print `coding_agent/print.rs:220` | O | 已接线 |
| `before_agent_start` | `plugins.emit` | `plugins.emit` | `agent_session/prompt_loop.rs:81`; print `coding_agent/print.rs:3792` | T（system prompt、注入的消息） | 已接线（print 注入走 loop preamble） |
| `agent_start` | `emit_extension` | `emit_native` | `agent/agent_loop.rs:1432` | O | 已接线 |
| `agent_end` | `emit_extension_lazy` | `emit_native` | `agent/agent_loop.rs:3105` | O | 已接线 |
| `agent_before_settle` | `plugins.emit` | `plugins.emit` | `agent_session/settle.rs:1067`; print `coding_agent/print.rs:3963` | T（continue/entries） | 已接线（print 在继续前重新投影 session） |
| `agent_settled` | `plugins.emit` | `plugins.emit` | `agent_session/prompt_loop.rs:724`, `:2629`; print `coding_agent/print.rs:4057` | O | 已接线 |
| `turn_start` | `emit_extension` | `emit_native` | `agent/agent_loop.rs:1467`, `:1789` | O | 已接线 |
| `turn_end` | `plugins.emit` | `plugins.emit` | `agent_session/settle.rs:1016`; print `coding_agent/print.rs:3713`（hook 构建器 `:1037`） | T（continue） | 已接线 |
| `message_start` | `emit_extension_lazy` | `emit_native` | `agent/agent_loop.rs:1826`, `:2276`, `:2689`, `:4415`, `:4496` | O | 已接线 |
| `message_update` | runtime 直接 | `emit_native` | `agent/agent_loop.rs:4204`（原生），`extensions/handle/mailbox.rs:569`（JS） | O | 已接线（原生默认精简；`wants_message_update_content` 选择启用 `message.content`） |
| `message_end` | runtime 直接 | `emit_native` | `agent/agent_loop.rs:190`（原生），`:194`（JS） | T（替换 message） | 已接线 |
| `tool_execution_start` | `emit_extension_lazy` | `emit_native` | `agent/agent_loop.rs:2222`, `:3318` | O | 已接线 |
| `tool_execution_update` | runtime / `plugins.emit` | `emit_native` | `agent_session/tools.rs:390`, `:422`, `:445`; `notifications.rs:981` | O | 已接线 |
| `tool_execution_end` | `emit_extension_lazy` | `emit_native` | `agent/agent_loop.rs:2252`, `:3369` | O | 已接线 |
| `tool_call` | `dispatch_hosted_event` | `plugins.emit` | `agent/tool_execution.rs:1918` | B, M（input） | 已接线 |
| `tool_result` | `dispatch_hosted_event` | `plugins.emit` | `agent/tool_execution.rs:2197` | T（content/details/error） | 已接线 |
| `model_select` | `plugins.emit` | `plugins.emit` | `agent_session/models.rs:59` | O | 已接线 |
| `thinking_level_select` | `plugins.emit` | `plugins.emit` | `agent_session/models.rs:211` | O | 已接线 |
| `user_bash` | runtime emit | `emit_native` | `agent_session/runtime_loader.rs:1057` | T（operations/result） | 已接线 |
| `input` | `plugins.emit` | `plugins.emit` | `agent_session/prompt_input.rs:90` (JS), `:149` (both); print `coding_agent/print.rs:3491` | T（text/images） | 已接线（每个位置式 prompt） |
| `terminal_input` | `ExtensionHandle::emit_with_timeout`（prelude `ctx.ui.onTerminalInput` 列表） | `PluginHost::dispatch_terminal_input`（原生事件；先查 `UiService::on_terminal_input` registry） | `tui/terminal.rs:11224`（输入门）→ `tui/terminal_input.rs:479` → `plugins/host.rs:1481`（`dispatch_terminal_input_with_timeout`） | B, M（消费 / 替换 `data`） | 已接线（上游 `onTerminalInput` 的桥；每个物理输入一个块；内联 5 ms，延迟 5 s fail-open） |
| `ui_prompt_start` | prelude `withUIPrompt` | `emit_native` | `agent_session/plugin_services.rs:1762`（原生对话框） | O | 已接线 |
| `ui_prompt_end` | prelude `withUIPrompt` | `emit_native` | `agent_session/plugin_services.rs:1779`, `:1803`（drop 路径） | O | 已接线 |
| `mcp_servers_change` | `js.emit`（直接 handle） | `emit_native` | `plugins/builtin/mcp.rs:1437`（原生于 `:1442`） | O | 已接线（每个面一份；按 registry 重建合并） |

`session_before_compact` 是一个带类型的结果：`PluginEventOutcome::SessionBeforeCompact` 通过共享的合并层
携带 `{cancel, compaction}`（`plugins/plugin.rs:130-145`、
`plugins/merge.rs:197-214`），因此 JS 和原生 handler 都可取消和替换；`print` 消费
相同的 `dispatch_before_compact` 决策（`agent_session/compact.rs:1725`）。

**`pir print` 宿主。** 一次性宿主在没有 `AgentSession` 的情况下驱动 agent loop，但通过共享 adapter 发出
相同的生命周期：`session_start`（`coding_agent/print.rs`）、
启动时的 `resources_discover`、针对**每个**位置式 prompt 的 `input`（`source` 是 print 的
历史值 `"rpc"`）、每个 prompt 的 `before_agent_start`（注入的消息走 loop preamble，因此
`message_start`/`message_end` 和替换都生效）、`turn_end`（`print_turn_end_hook`）、
`agent_before_settle`（`continue` 会重新投影 transcript，使 `custom_message` / `context_edit` /
`compaction` 草稿进入下一次请求）、`session_before_compact`、`session_compact`、
`session_compact_failed`、`agent_settled`；loop 级事件通过宿主到达原生插件。

Print 限制：compaction **仅基于阈值**（`reason` 始终为 `"threshold"`），且
通知排空只应用安全的**可操作子集**（`print.rs:1054-1185`）：`sendMessage` 会 steer
进正在准备的运行或持久化一条自定义消息条目，`sendUserMessage` 仅在准备期间 steer，
`appendEntry` / `setSessionName` / `setLabel` 会持久化，`abort` 取消当前
运行；`setModel` / `setThinkingLevel` / `compact` / `shutdown` 会记录日志并被忽略（print 每次调用只解析
一次模型和 compaction 配置）。分页 session 使用**扩宽回退**：当阈值 compaction 无法触发时
（`:4379-4412`）以及分页 compaction 失败后（`:6630-6652`），print 会扩宽到完整驻留视图，
因此请求看到的是完整 transcript，而非被截断的尾部。extension 的 `abort` 只让当前运行 settle；
后续 prompt 会以新信号继续（`:3455-3470`、`:3691-3700`）。`notify` / `status` 保持其 stderr 诊断路由。
**Print SessionEvents** 馈入一个有界、非阻塞的插件桥，因此
`compaction_start`/`end`、`auto_retry_*`、`bash_execution_update`、`background_tool_end`、
`summarization_retry_*` 和 `entry_appended` 能到达插件 handler 以及 JSON stdout sink。

Session 事件桥（上游 `AgentSessionEvent` 名称，位于 `ExtensionEvent` 联合之外；
为仅原生、仅 JS 及混合宿主安装——`agent_session/notifications.rs:108-115`——
一个有序队列）。直接的 `agent_settled` / `entry_appended` / `session_info_changed` 站点拥有
两个面；桥会跳过它们以避免重复投递（`notifications.rs:147-158`）。Compaction
hooks 会先冲刷排队的桥（`plugins/host.rs:2114`、`flush_session_event_backlog`），因此两个
面都能观察到 `compaction_start → session_before_compact → session_compact → compaction_end`（失败时为
`compaction_end → session_compact_failed`）：

| 事件 | JS 面 | 原生面 | 来源 | 状态 |
|---|---|---|---|---|
| `queue_update` | `plugins.emit` | `plugins.emit` | `agent_session/queue.rs:81`; `build.rs:1117` | 已接线 |
| `compaction_start` | `plugins.emit` | `plugins.emit` | `agent_session/events.rs:518` | 已接线 |
| `compaction_end` | `plugins.emit` | `plugins.emit` | `agent_session/compact.rs:163`; `prompt_loop.rs:1875` | 已接线 |
| `auto_retry_start` | `plugins.emit` | `plugins.emit` | `agent_session/stream.rs:100` | 已接线 |
| `auto_retry_end` | `plugins.emit` | `plugins.emit` | `agent_session/stream.rs:112` | 已接线 |
| `bash_execution_update` | `plugins.emit` | `plugins.emit` | `agent_session/bash.rs:145` | 已接线 |
| `background_tool_end` | `plugins.emit` | `plugins.emit` | `agent_session/background.rs:784` | 已接线 |

仅原生的展示事件（上游没有对应的 `on`；`ctx.ui.*` 通知的无头投影）：`status`、`extension_ui_request`
（`agent_session/notifications.rs:357`、`:365`）。

`pi.on` 对中央注册表采取 fail-closed（`crates/pir-core/src/plugins/coverage.rs::is_known_event`；
prelude 调用 `isKnownEvent`）。可接受集合恰好是 `WIRED_NATIVE_EVENTS` +
`NATIVE_ONLY_EVENTS`（`status`、`extension_ui_request`）+ `SYNTHETIC_EVENTS`（`entry_appended`、
`thinking_level_changed`、`history_trimmed`（PIR-BIN-075：无存储的临时历史裁剪
通知）、三个 `summarization_retry_*` 名称、`run_failed`、
`provider:refreshModels`）+ 树内测试 harness 使用的隐藏 `TEST_ONLY_EVENTS`。未知名称在加载时
抛 `TypeError`（`pi.on: unknown event name ...`）；自定义总线事件使用 `pi.events.on`。

## 标记块（机器校验）

`tests/hook_coverage.rs` 要求两个块与 `crates/pir-core/src/plugins/coverage.rs` 完全一致（集合
相等，每行一个事件）。`WIRED_NATIVE_EVENTS` 有 49 个条目；`UNSUPPORTED_NATIVE_EVENTS` 为
空。

<!-- wired-native-events -->
project_trust
resources_discover
mcp_servers_change
session_start
session_info_changed
session_before_switch
session_before_fork
session_before_compact
session_compact
session_compact_failed
session_shutdown
session_before_tree
session_tree
context
context_with_system
cache_warming_decision
before_provider_request
before_provider_headers
after_provider_response
provider_stream_event
before_agent_start
agent_start
agent_end
agent_before_settle
agent_settled
turn_start
turn_end
message_start
message_update
message_end
tool_execution_start
tool_execution_update
tool_execution_end
tool_call
tool_result
model_select
thinking_level_select
user_bash
input
terminal_input
ui_prompt_start
ui_prompt_end
queue_update
compaction_start
compaction_end
auto_retry_start
auto_retry_end
bash_execution_update
background_tool_end
<!-- /wired-native-events -->

<!-- unsupported-native-events -->
<!-- /unsupported-native-events -->

## TUI 能力矩阵

上游 `ExtensionUIContext` → pir 的原生 `UiService` / `PluginContext`。JS 面：prelude 的
`ctx.ui.*`；原生面：绑定的 service（`PluginContext::ui()`），状态单元则使用 `StatusService`。

| 能力 | JS 面 | 原生面 | 对等性 / 原因 |
|---|---|---|---|
| `select` / `confirm` / `input` / `editor` | prelude（`select` → `DialogRequest`） | `UiService::{select, confirm, input, editor}` | 完整；共享请求/回复队列，原生 id 范围 |
| `notify` | `notify` 宿主函数 | `UiService::notify` | 完整 |
| `setStatus` | `setStatus` 宿主函数 | `StatusService::set_status`（经由 `ctx.status()`） | 完整；访问器不同（活动状态单元，而非通知） |
| `setWidget(key, string[] or factory)` | `setWidgetJson` / `widgetRenderers` 往返 | `UiService::set_widget_static` / `set_widget` / `clear_widget` | 静态行完整；原生工厂通过共享的 `FactoryWidget` 缓存渲染（`FactoryRendererInvoker`，原生优先；移除后暴露 JS 工厂） |
| `setFooter(factory)` / `setHeader(factory)` | `footerRenderers` / `headerRenderers` 往返 | `UiService::set_footer` / `set_header` | 已接线：原生 bar 工厂替换 footer/header；`None` 恢复内置 |
| `setWorkingMessage` / `setWorkingVisible` / `setWorkingIndicator` / `setHiddenThinkingLabel` | 通知 | `UiService::set_working_message` / `set_working_visible` / `set_working_indicator` / `set_hidden_thinking_label` | 完整 |
| `setTitle` / `pasteToEditor` | 通知 | `UiService::set_title` / `paste_to_editor` | 完整 |
| `setEditorText` / `getEditorText` | 宿主函数 / 共享单元 | `UiService::set_editor_text` / `editor_text` | 完整 |
| `setTheme` / `theme` / `getAllThemes` | 主题注册表 | `UiService::set_theme` / `theme` / `themes` | 完整 |
| `getToolsExpanded` / `setToolsExpanded` | 共享运行时单元 | `UiService::tools_expanded` / `set_tools_expanded` | 完整（与 TUI 的 Ctrl+O 写入同一个 `RuntimeState::tools_expanded` 单元） |
| `onTerminalInput` | prelude handler 列表，经由 `terminal_input` 桥派发 | `UiService::on_terminal_input` + `AgentPlugin::on_event("terminal_input")` | 完整：每个块在内置处理之前派发一次；`{consume}` 停止，`{data}` 替换；见偏差 6 |
| `custom`（overlay 组件） | prelude `custom`：构建组件并将 `uiDialog("custom")` 路由到共享 overlay 漏斗（`prelude.js.txt:695`） | `UiService::custom`（`plugin_services.rs:2333`，`start_custom_overlay` `:2011`） | 在 TUI 中已接线：相同的对话框槽位/队列/截止时间；组件渲染并接收输入/焦点，`done(value)` 在共享漏斗上 settle；`options.blocked` 为内联和 overlay 形态报告 OSC 7501，在 `setHidden()` 期间保持。非 UI 宿主：JS `undefined`，原生 `capability("ui","custom")` |
| `setEditorComponent` | 仅为 `getEditorComponent` 记录，从不渲染 | 未绑定 | **按设计不支持**：pir 的编辑器是原生 Rust 组件，没有字节级编辑器工厂接缝（在 prelude 中有说明） |
| 对话框（`ui_prompt_start/end`） | prelude `withUIPrompt` | 原生 `native_ui_prompt` 守卫 | 每个原生对话框完整（首次 poll 时 start，在 ok/cancel/timeout/error/drop 时恰好 end 一次） |

## 刻意偏差

1. **不加载 npm 模块。** QuickJS 将 SDK packages（`@earendil-works/pi-coding-agent`、
   `pi-agent-core`、`pi-tui`、`pi-ai`、……）作为虚拟模块 shim；Node 内置模块和 npm 依赖
   无法解析（[packages.md](packages.md)、[extensions.md](../../extensions.md)）。Hook 名称/payload 不受影响。
2. **`session_start` 原因。** `startup`（首个 prompt / print 启动）、`reload`（原生 reload
   面；JS actor 自行 reload），以及当存储被替换时的 `new`/`resume`/`fork`
   （`session_store.rs:1123`）；`session_shutdown` 原因：`quit`、`reload`，以及相同的
   按操作 `new`/`resume`/`fork`（存储替换，`session_store.rs`）。
3. **`session_before_switch` 原因——对 switch 操作已解决（2026-11）。**
   `session_before_switch` 和替换用的 `session_shutdown` 携带上游的按操作
   原因：`newSession`（`new`）和 `switchSession`/`importFromJsonl`（`resume`，**包括**与
   出让 session 父级关联的目标——PIR-BIN-110；上游在此硬编码 `resume`，
   `agent-session-runtime.ts:204/:212/:218, :379/:391/:397`），由
   `session_events_parity` 序列测试固定。clone / 在当前点 fork 的接缝
   （`replace_session_storage_forked`）现在运行上游的 FORK 生命周期，残余问题
   已闭合：`/clone` 是 `fork(currentLeafId, {position: "at"})`
   （interactive-mode.ts:5534-5552、rpc-mode.ts:619-628），因此 `session_before_fork` 以该
   条目触发且可取消（agent-session-runtime.ts:150-165/:267），`session_shutdown`/`session_start`
   携带原因 `fork`（:299/:320/:334、:305/:326/:345），且任何替换——`new`、`resume` 或
   `fork`——都不 emit `session_tree`（仅 `navigateTree`，agent-session.ts:4200-4204）或
   `queue_update`（teardownCurrent 静默处置队列，:167-178）。switch/fork 操作原因
   已无偏差。
4. **`session_before_tree` 的 `signal` 是状态快照。** 上游传入活动的 `AbortSignal`；
   pir 的 JSON wire 携带 `{aborted: false}`（形状同 `session_before_compact`）；宿主侧
   在分支摘要期间按 Esc 仍是活动接缝（`abort_branch_summary`）。
5. **原生对话框的 `ui_prompt_*` 只发给原生插件。** JS prelude 为 JS
   对话框 emit 这一对；按对话框而非仅最外层（上游的嵌套计数器适用于 JS 递归 prompt）。
6. **`terminal_input` 派发是异步的，决策可延迟。** 上游监听器在 TUI 线程上同步运行，
   可能阻塞输入/渲染；pir 在专用线程上运行它们并**内联等待 5 ms**，未命中则延迟
   （后续输入排在其后），直到迟到的答案应用到原始块（`pass`/`consume`/`replace`；
   替换会被旁路标记）。延迟上限为 **5 s**（`TERMINAL_INPUT_DEFER_BUDGET`、`PIR_TUI_TERMINAL_INPUT_BUDGET_MS`；
   正数上限 60000，无效/零/负数 → 5000）；到期 fail-open 并丢弃答案。
   请求队列上限 64；溢出 fail-open；超上限的替换（4 KiB/256 个事件）会被
   消费并给出诊断。面顺序：原生 registry → 原生插件 handler → JS
   `ctx.ui.onTerminalInput`。Crossterm 事件会被重新编码为规范转义写法，因此 `"!"`、
   `"\x1b[A"` 和 `"\x1b[200~…\x1b[201~"` 会以相同方式匹配；包含鼠标/焦点事件。
7. **`setEditorComponent` 仅作记录。** JS 面为 `getEditorComponent()` 记录工厂，
   但从不渲染自定义编辑器；没有缺失的原生等价物。
8. **原生 `message_update` payload 默认精简，可按插件选择启用内容。** 提升后的
   `message` 保留标量字段但省略累积的 `message.content`（O(delta) 热路径）。
   原生插件将 `AgentPlugin::wants_message_update_content()` 覆盖为 `true`；宿主在构建时
   快照该值，loop 为每个 delta 构建完整 payload（O(reply)）；`message_end`
   携带最终 message，JS 面保持完整 payload。
9. **`message_update` 还携带流的终止帧。** 上游 `pi.on("message_update")` 仅对
   内容块 delta 运行（`agent-loop.ts:426-473` 从不为 `start` / `done` / `error` emit 该事件）；
   pir 还会投递 `assistantMessageEvent.type == "start"`（初始 partial）
   和 `"done"`/`"error"`（终止 message）。因此计数会不同（`tool-ok`：同一对话
   pir 11 次 vs pi 7 次）。只关心 delta 的 handler 应根据事件类型分支。
10. **Session 事件桥名称仅在 pir 上是 `pi.on` 事件。** 上游用
    `session.subscribe` 注册 `compaction_start`/`compaction_end`/`queue_update`/`entry_appended`，而非
    `pi.on`；调用 `pi.on("compaction_start")` 的 pi extension 永远不会触发（已在 pi
    1.4.0 上验证）。pir 把相同名称路由到两个 hook 面（上表），因此针对 pir 编写的 handler
    能看到它们，而同样的 handler 在 pi 上不会——该桥是 pir 的扩展，而非
    上游接口面。
11. **`entry_appended` 扇出。** pir 为每条持久化的 transcript 消息投递 `entry_appended`
    （user/system/assistant/toolResult）；上游的 `pi.on`/`session.subscribe` 只为
    `pi.appendEntry()` 自定义条目和 boundary/context-edit 草稿 emit。因此在 handler 中
    统计 append 次数会按设计有所不同；每条消息的处理请使用 `message_start`/`message_end`。
12. **Payload 扩展与省略（handler 可见）。**
    - `session_compact` 在上游的 `compactionEntry` 之外还携带 `compaction`（summary/firstKeptEntryId/tokensBefore/
      estimatedTokensAfter/usage/details）；它支撑
      `ctx.compact({ onComplete })`。
    - `entry_appended`、`bash_execution_update`、`queue_update`、`session_tree` 的 payload 形状是
      pir 的 session 事件形状（`entry`/`delta`/`steering`+`followUp`/`newLeafId`+`oldLeafId`）。
    - `tool_result` 在工具未报告时省略 `details` 和 `usage`（上游的事件键
      存在但值为 `undefined`）。
    - `input` 始终携带 `images: []` 和 `streamingBehavior: null`；上游在缺失时
      省略这两个键。
    - Compaction 摘要请求在 pir 上会运行 provider hooks（`before_provider_request`、
      `after_provider_response`、`provider_stream_event`）；上游的 `completeSummarization`
      不传 `onPayload`/`onResponse`，因此那里只有 `before_provider_headers` 会触发（实测：
      一次手动 compaction 对话中 `before_provider_request` 为 5 次 vs 4 次）。
    - `agent_end.messages` 是该运行产生的消息减去调用方提供的起始 prompt
      （上游包含它）；见 PIR-BIN-047。
13. **中止路径不派发 `agent_before_settle`。** 上游的 settle loop 在
    pre-settle 边界之前检查运行的 abort 请求（`agent-session.ts:1900-1907`），因此被取消的轮次
    会 emit `turn_end -> agent_end -> agent_settled{aborted:true}`，且边界调用为零。pir 的
    AgentSession settle loop 和 print settle loop 采取相同的提前退出（`abort_requested`
    来自运行的 terminal/abort 标志/session 标志，位于 `agent_session/prompt_loop.rs`；print 中的
    运行信号位于 `coding_agent/print.rs`）：没有边界派发、没有生效的 `continue`、中止后也不再额外
    `agent_start`/`agent_end` 对。被取消的 tool call 仍会经过
    `tool_execution_start -> tool_call -> tool_result -> tool_execution_end`（上游在读取 abort
    信号之前准备并 await `beforeToolCall`），被中止的结果作为其
    `tool_result`/`tool_execution_end`，因此 handler 恰好观察一次取消。
14. **工具 hook 顺序是 `tool_execution_start` 然后 `tool_call`。** 上游在 `prepareToolCall(..., beforeToolCall)`
    之前 await start emit（agent-loop.ts:553-566 串行，608-620
    并行）；pir 的调度器把 start 帧排入其进度通道，并在派发门控前让出一次
    （仅当同时存在进度消费者和 `tool_call` 观察者时），因此 handler 先看到 start。
    `tool_execution_start.args` 是 assistant 消息的原始调用参数，绝不是门控的重写结果；
    修改后的 input 通过 `tool_call` 到达工具，`tool_result` 看到的是实际执行的 payload。
