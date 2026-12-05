# `todo` 内置扩展 —— `@juicesharp/rpiv-todo` 的原生移植

`builtin:todo` 是 npm 包 **`@juicesharp/rpiv-todo` v2.12.0** 的原生 Rust 移植（安装后的参考副本：
`~/.pi/agent/npm/node_modules/@juicesharp/rpiv-todo`）。它提供面向模型的 `todo` 工具、`/todos` 斜杠命令，
以及基于 transcript 的任务列表持久化。

- 纯领域部分：`crates/pir-builtin-todo/src/`（类型、状态机、依赖图、reducer、
  envelope、replay、LRU session 存储 —— 已发布，不依赖引擎）。运行时部分：
  `crates/pir-core/src/plugins/builtin/todo.rs`（`todo` 工具、`/todos`、overlay、
  `ToolResult` 适配器）；特性 `todo`；入口 `crates/pir-core/src/plugins/builtin.rs`
  （`name: "todo"`，`replaceable: true`）。
- 上游契约以此为准：`docs/tool-schema.md`；本文档只记录 pir 的语义和
  偏差。测试：`crates/pir-builtin-todo/tests/*.rs`（纯领域）；
  `tests/suites/todo_builtin.rs`（注册、`/todos`、持久化、CPU 不变量）；
  `tests/suites/sdk.rs`（`.builtin("todo")`、session 文件往返）。

## 1. 工具契约

只有一个工具 `todo`，包含七个动作 —— `create`、`update`、`batch`、`list`、`get`、`delete`、`clear` —— 以及
上游的参数集合（`subject`、`description`、`activeForm`、`status`、`blockedBy`、`addBlockedBy`、
`removeBlockedBy`、`owner`、`metadata`、`id`、`includeDeleted`），再加上 pir 用于 `batch` 的 `updates` 数组。
`todo_parameters_schema()` 生成 JSON Schema：上游的属性/枚举/描述保持不变，
`batch`/`updates` 是新增的。

`create` 接受可选的 `status`，因此任务可以直接以 `in_progress` 或 `completed` 开始（默认值
仍为 `pending`；`deleted` 会被拒绝）。`update` 本来就可以在 `pending`、`in_progress` 和
`completed` 之间直接迁移。`batch` 按顺序应用一个非空的 `create`/`update`/`delete`/`clear` 操作数组，并
**原子地提交**：每个条目都针对一份临时状态进行归约，任何条目失败则保持之前的列表
不变。`list`/`get` 以及嵌套的 `batch` 条目会被拒绝；每次调用上限为 100 个条目。这让模型可以
在一次请求中完成一个任务并开始下一个，而不必为每次状态变更都花一轮对话。

状态机（same→same 的转换是被接受的无操作）：

| 起始状态 | 允许的目标状态 |
| --- | --- |
| `pending` | `in_progress`、`completed`、`deleted` |
| `in_progress` | `pending`、`completed`、`deleted` |
| `completed` | `deleted` |
| `deleted` | _（终态）_ |

`delete` 做墓碑标记（任务保留，以便历史 `blockedBy` 边仍能解析）；`clear` 丢弃一切并把
id 计数器重置为 1。依赖关系在任何变更之前都会被验证（悬空、已墓碑化、自我阻塞、环）；
`addBlockedBy`/`removeBlockedBy` 是累加式；`metadata` 逐键合并，`null` 删除某个键，清空后的
记录会移除该字段。

响应 envelope 沿用上游的：

```json
{
  "content": [{ "type": "text", "text": "..." }],
  "details": { "action": "...", "params": {...}, "tasks": [...], "nextId": 3, "error": "..." }
}
```

`details` 就是持久化格式：每次调用（包括被拒绝的调用）都会嵌入变更后的完整快照。
拒绝是**带内**的：content 为 `Error: <message>`，`details.error` 为裸消息，`is_error` 保持
`false`（与上游一致），状态不变。

对于 `docs/tool-schema.md` 中的每一种情况，错误字符串都与上游逐字一致（`subject required for create`、
`blockedBy: #N not found|is deleted`、`id required for <action>`、`#N not found`、冗长的 `update requires at
least one mutable field: …`、`illegal transition <from> → <to>`、`cannot block #N on itself`、`addBlockedBy:
…`、`#N is already deleted`）；有界记录保护会新增一些（§5）。pir 特有的新增项有
`cannot create a deleted task`、`batch requires a non-empty updates array`、`batch supports at most 100 updates
(got N)`、`batch item N: unknown action`、`batch item N: nested batch is not allowed`、`batch item N: list|get
is read-only; call it directly`，以及带前缀的 reducer 错误 `batch item N (<action>): <message>`。

## 2. 持久化语义

### 状态从何而来

1. **实时**：`TodoTool::run` 把变更应用到活动 session 槽并提交（上游的 `execute() →
   commitState` 接缝）。`tool_call`/`tool_result` 刻意**不**作为实时来源：pir 的 agent 循环
   只把它们分派给 JS 运行时句柄（`agent::tool_execution::{gate_tool_calls, emit_tool_results}`）。
   `tool_result` 保持作为**防御性的第二来源**（匹配的 `todo` envelope 对直接分派的主机来说是一次幂等的整状态
   REPLACE），但插件不声明对此感兴趣，从而避免每批次的托管结果扇出；`tool_call` 不被消费（它在执行前
   触发，仅含输入）。
2. **Replay**：`AgentPlugin::on_session_context`。主机在每次 prompt 之前和每次运行之后推送一个
   `SessionContextSnapshot`；当它携带 `entries`（序列化的 `Vec<Message>`）和 `session_id` 时，插件
   重建该槽。过滤规则沿用上游：**最后一个**满足 `role == "toolResult"`、`toolName ==
   "todo"`、且 `details` 对象形如 `{tasks: [...], nextId: <number>}` 的条目胜出（last-write-wins，
   **替换**，绝不合并）。`details.tasks[].status` 等反序列化为与 envelope 写入时相同的 `Task` 结构，
   因此快照可以无损往返；多余字段被忽略，所以由 JS 包生成的 session 可以重放进内建扩展 —— 从
   `pi install npm:@juicesharp/rpiv-todo` 切换到 `builtin:todo` 会保留列表。

### 触发点与开销

只有在可能改变状态时才执行 replay：

| 情况 | 工作量 |
| --- | --- |
| `snapshot.entries` 不是数组（仅模型的主机，例如带内联插件、无 JS 运行时的 SDK session） | 什么都不做；实时状态保留 |
| entries 指纹 == 该槽缓存的指纹 | 一次廉价的过滤 + 结构哈希遍历，**零反序列化**，不写状态 |
| 指纹发生变化（结果被追加、删除、编辑、截断） | 一次廉价遍历**加上恰好一次**对最后一个匹配快照的反序列化和一次状态替换 |
| `session_start` / `on_reload` | replay 缓存失效；下一次推送即为权威 |
| `on_shutdown` | 丢弃所有槽 |

指纹是对每个匹配的 `todo` 结果的 `(entries.len(), toolCallId, timestamp,` 以及 `details` 的结构哈希）
计算 FNV-1a 得到的。它在追加、截断、分支切换以及任何对结果快照内容的编辑时变化，而对于无法影响
任务列表的重写则保持不变。

只有当指纹发生变化时，才会反序列化 transcript 中**最后一个**匹配的快照。若其 `details` 通过了
形状检查但任务反序列化失败，扫描会回退到上一个形状匹配的结果（对于格式良好的 transcript 仍只需一次
反序列化）。

### 幂等性与边界

- 对同一 transcript replay 两次，第二次是无操作；replay 一个包含最新快照的 transcript 会精确重现
  实时状态，包括 `nextId`（id 绝不重启或重复）。
- **压缩**会截断 transcript：幸存的最新快照胜出（若截断丢弃了所有结果则重置为空，`nextId: 1`）。每次成功调用都会重新嵌入
  完整列表，因此任务在保留其结果的任何截断下都能存活。
- `/resume` / `/reload` / session 替换会构建一个新的主机；第一次 entries 推送会恢复列表。状态
  以 `session_id` 为键（LRU，8 个槽）。
- 不带 `entries` 的推送（无 JS 运行时）无法 replay；实时状态和已持久化的 transcript 保留。SDK 的
  内联 `.builtin("todo")` 走这个分支。

## 3. `/todos`

在无 UI/print session 中，`/todos` 会按状态分组打印整个列表，独立于
任何行预算：

```
2/7 completed · 1 in progress · 4 pending
── Pending ──
  ○ #4 Register DI bindings
  ○ #5 Add integration tests    ⛓ #4
── In Progress ──
  ◐ #3 Create DemoTodoRepository (creating the repository)
── Completed ──
  ✓ #1 Create DemoTodo domain entity
```

表头计数会省略零值；各分区仅在非空时出现；墓碑项从不列出。空列表：`No
todos yet. Ask the agent to add some!`。无 UI：`/todos requires interactive mode`（`ok = false`）。

**交互式列表。** 在 UI session 中，`/todos` 会打开一个聚焦的 `ctx.ui.custom` overlay。`↑`/`↓` 移动
选择，`enter` 展开所选任务的描述/所有者/依赖，`space` 推进
`pending → in_progress → completed`，`d` 将所选任务墓碑化，`esc` 关闭。工具所用的同一个
`apply_mutation` reducer 执行编辑，因此验证、依赖规则和
transcript 快照保持一致。overlay 每次 tick 都从实时 `TodoStore` 渲染；不需要
按按键的重绘管线。

**Dock 小组件。** 插件还注册了一个原生小组件工厂（`ctx.ui.setWidget("todos", …)`，
`WidgetPlacement::Overlay`），可一览式地渲染分组列表。它在每次工具变更、
`/todos`、transcript replay、`/reload` 和 session 启动后重绘。列表会裁剪到帧宽度并限制为 12
行；`ctrl+shift+t` 切换单行计数摘要，因此常驻可见的 dock 保持小巧，而聚焦的
overlay 承载完整细节。

**文本通道。** Rust 命令唯一对宿主可见的文本输出是 `CommandOutcome.error`（`mcp` 内置扩展的
先例），因此 print 模式的列表借助该字段传递，并带 `ok = true`。print 模式会打印它（`[ext] command:todos:
…`）；交互式 session 则使用上面的 overlay。

## 4. 特性控制

- `Cargo.toml` 中的 `todo = []`，属于 `full` 的一部分。受门控：该模块、工厂入口，以及 `BUILTIN_FEATURES`
  诊断行。
- 裁剪构建会如实报告 `builtin:todo`：*“Built-in extension `builtin:todo` is not compiled into this
  build (the `todo` feature is off)”*；真正未知的名称则保留上游的 *“Unknown built-in extension:
  builtin:todo”* 措辞。
- 可替换：用户扩展若注册了 `todo` 工具或 `todos` 命令，则内建扩展会被省略。可用
  `disabledBuiltinExtensions: ["todo"]` 显式禁用。
- 内建扩展只注册：`todo` 工具、`todos` 命令，以及 `ctrl+shift+t` 折叠定义。
  它不声明任何 flag。

## 5. 内存与 CPU

| 方面 | 上限 |
| --- | --- |
| 每个 session 的状态 | O(tasks)；`TodoState { tasks, next_id }`，别无派生数据 |
| 记录 | `MAX_TASKS_PER_SESSION` = 1000 个任务；`MAX_METADATA_BYTES` = 每个任务 16 KiB；`MAX_SUBJECT_CHARS` = 1024；`MAX_DESCRIPTION_CHARS` = 8192；`MAX_ACTIVE_FORM_CHARS` = 256；`MAX_OWNER_CHARS` = 256 |
| session 映射 | LRU，`MAX_SESSION_SLOTS` = 8；在 `on_shutdown` 时清空 |
| Replay | 每次推送一次廉价遍历：O(entries) 过滤 + 只对**最后一个**匹配快照做结构哈希（外加条目/匹配计数），指纹不变时**零**反序列化；变化时，恰好一次 O(tasks) 反序列化。每次运行推送 ≤ 2 次，绝不按增量推送 |
| Reducer | 验证后原地修改；无操作比较时只克隆被更新的任务；`detect_cycle` 是迭代式 O(V+E) DFS（无递归，在任务上限下栈安全） |
| Batch | 最多 `MAX_BATCH_ITEMS` = 100 个操作；每次调用一次快照克隆加一份工作 `TodoState` 克隆（而非按条目），仅在所有条目都成功时才提交 |
| 清理器 | 单次 O(chars) 遍历，无正则 |
| 事件 | `events()` = `["session_start"]`：经由门控循环路径（宿主 `has_handlers`/`has_native_handlers` 门控），`message_update` 和每批次 `tool_result` 扇出永远不会到达插件。直接的 `PluginHost::emit("tool_result", …)` 仍会到达防御性分支，其中只有匹配的 `todo` envelope 才会替换状态 |

由 `tests/suites/todo_builtin.rs` 和模块单元测试固定。

## 6. 与上游的偏差（各具理由）

| # | 上游（`rpiv-todo` 2.12.0） | pir | 理由 |
| --- | --- | --- | --- |
| 1 | 在 `session_start` / `session_compact` / `session_tree` 时通过遍历分支进行 replay；每次生命周期事件都重新遍历 | 在宿主的 `on_session_context` 推送（entries + session id）时 replay，由指纹门控；每次推送一次遍历，未变化则跳过 | pir 在那些时点推送 transcript（外加 `/resume`/`/reload`）；单一内存接缝，无分支 API；每次运行一次扫描而非两次，相同的推送不会回滚 |
| 3 | 实时状态在 `execute()` 中提交；`tool_execution_end` 处理器重绘 overlay | 相同的提交接缝；`tool_result` envelope 作为幂等的第二来源被接受（替换），但**不被声明**；`tool_call` 不被消费 | pir 只把 `tool_call`/`tool_result` 分派给 JS，因此实时提交是唯一始终触发的来源；声明 `tool_result` 会为已发布状态克隆每个负载 |
| 4 | 模块级 `sessions` Map + `activeRenderSession` 指针 | 每个插件实例的存储，以 session id 为键，LRU 封顶 | 每个 session 主机一个插件实例；上限约束被复用的实例 |
| 5 | 无界的任务/元数据/文本 | `MAX_TASKS_PER_SESSION`、`MAX_METADATA_BYTES`、按字段的字符限制，并新增带内错误字符串 | 必须有界内存；transcript 受宿主约束，插件状态也必须如此 |
| 6 | TypeBox 拒绝畸形形状；`metadata: null` 抛错；`{"description": null}` 存储 `null` | 解析器报告 `invalid params: …`；`null` 的可选字段表示“缺席”（无变更），绝不存储 `null` | 模式不可能出现的输入得到带内错误；`null` 作为“未设置”即 Rust 的 `Option` |
| 7 | 不可变 reducer（每次变更产生新数组） | 原地 reducer，先验证 | 可观察契约相同（拒绝绝不改变状态），每次变更 O(1) 而非 O(tasks) |
| 8 | 无执行模式开关 | `execution_mode: sequential`、`supports_background: false` | 同一批次中的两个 `todo` 调用不得交错执行读-改-写；id 分配遵循调用顺序；后台化的结果会落在其轮次之后 |
| 9 | `details`/`params` 的键插入顺序 | `serde_json` 映射顺序（已排序） | JSON 语义相同；消费者按键查找 |
| 10 | `id` 是 JS number；`-1` 会到达 reducer 并报告 `#-1 not found` | Id 是 `u64`；负 id 为 `invalid params: id must be a non-negative integer` | Rust 类型诚实；模式本就要求非负数 |
| 11 | 表驱动的 `VALID_TRANSITIONS` 映射 | 单元格相同的 `matches!` 表，逐单元格固定 | 幂等、无分配、语义相同 |
| 12 | 基于正则的 `sanitizeTerminalText` | 手写的单次遍历扫描器 | 热路径上无正则；固定字符用例（CSI、C1 CSI、带/不带 ST 的 OSC、裸 ESC、C0/C1 控制符、U+2028/29、双向文本）均已覆盖 |
| 13 | 通过 `@juicesharp/rpiv-i18n`（9 种区域设置）做 i18n，带英文回退 | 仅英文字面量 | 无 i18n 层；超出范围 |
| 14 | `~/.config/rpiv-todo/config.json`（`maxWidgetLines`、`collapseKey`、`guidance`） | 不读取 | 原生 overlay 使用固定的 12 行/宽度裁剪和已注册的 `ctrl+shift+t`；配置文件尚不是设置面 |
| 15 | Overlay 小组件、折叠状态、“completion 行在轮次后淡出”、按行字形/颜色、`selectOverlayLayout`；只有前台 session 的 overlay 重绘 | 原生小组件工厂 + 折叠状态已移植；无按行颜色/淡出或 `selectOverlayLayout`。`ctrl+shift+t` 经 `PluginHost::invoke_shortcut` 到达原生处理器，由 TUI 按键路径经由 worker 路由 | 单一 overlay 机制（`ctx.ui.setWidget`、`WidgetPlacement::Overlay`）；Rust 支撑的快捷键与 JS 快捷键共享 TUI 按键路径，但在各自的线程上分派 |
| 16 | `/todos` 通过 `ctx.ui.notify(..., "info")` | UI session 打开聚焦的 `ctx.ui.custom` 列表（选择/展开/推进/删除）；print 模式保留 `CommandOutcome.error` 文本通道 | 交互式列表是主要界面；print 无法接收键盘输入 |
| 17 | 六个动作；每次调用一次变更 | 新增带 `updates` 数组的 `batch`；变更条目按序应用并原子提交（最多 100） | 否则模型每次状态变更都要花费一整次请求；批处理消除了 todo 专属的轮次税，而不改变上游动作 |
| 18 | `create` 总是以 `pending` 开始 | `create` 接受 `status: pending\|in_progress\|completed`；`deleted` 被拒绝 | 任务可以以其真实状态开始；一个 batch 可以创建并完成一个小任务而无需三次往返 |

其余一切 —— 上游的六个动作、参数名/语义、状态机、墓碑、依赖验证和
`blocks` 边、metadata 的 null 删除、envelope 形状、所有契约错误字符串、`list`/`get` 的内容行
以及 `/todos` 布局 —— 均遵循上游。
