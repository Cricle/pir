# 持久化规范（pir）

`crates/pir-durable/src/` 的规范性参考：上游 `@earendil-works/pi-durable`
`docs/spec.md` 的 **pir 侧摘要**。参考树为上游提交 `38ff99177`（包 `1.4.0`）；摘要起自
`2ec55d808`（包 `1.3.0`），并针对已移植模块对照 `38ff99177` 重新核对。任何此处未重述的内容以上游为准；§12 列出有意保留的 Rust 差异。本页**按设计固定于 1.4.0** —— 该点之后的漂移不在此重述。中文归档只有覆盖到 v1.5.2 的
[`upstream-drift-status.md`](archive/upstream-drift-status.md)；覆盖到 v1.8.0、取代它的最新审计目前只有英文版，见
[`docs/archive/upstream-drift-status-v1.8.md`](../../docs/archive/upstream-drift-status-v1.8.md)。这与 JS durable shim 是两回事，后者移植的是
1.2.0 版本的上游 `packages/durable`（`7d75a0e3e`）；重新固定该 shim 的工作被推迟。

```text
upstream package   pi/packages/durable
upstream spec      pi/packages/durable/docs/spec.md
upstream revision  38ff99177 (package 1.4.0; digest started at 2ec55d808, package 1.3.0)
pir module         crates/pir-durable/src/
```

**定位。** pir 镜像上游的兄弟拆分（`crates/pir-durable/src/` ↔ `pi-durable`）：本模块是 **`agent_loop`/`agent_session` 旁边的第二套
harness**，绝不是它们下面的引擎（见 `../RESULTS.md`）；不要在同一会话上叠加两套 turn driver。

`pir task` 宿主将各生命周期保持分离：durable Harness 在自己的 conversation/store 中保存
task/checkpoint 状态，而每个阶段通过任务 transcript 路径上的一个有界 `AgentSession` 运行。它不会在 durable conversation 内运行
AgentSession 循环，也不会让 durable crate 依赖引擎。

## Rust 快速上手（开发者用法）

`pir::durable` 是 **`pir-durable`** crate 的再导出。它默认开启（`durable` cargo feature 属于 `full`），并且 `pir-core`
将其再导出为 `pub use pir_durable as durable;`，因此 `use pir::durable::…`
与以前完全一致。精简嵌入可用
`--no-default-features`（不含 `durable`）去掉它，跳过其 5.6 万行；该 crate
本身只依赖 `pir-ai-types`/`pir-telemetry`，从不依赖引擎。
上游 `@earendil-works/pi-durable` 是一个库。pir 新增了 Rust CLI 宿主
`pir task`，用于创建和恢复 durable 多阶段记录。该宿主
应用追加系统提示、环境内/自定义 skills 与提示模板，以及
合并注册表工具选择，并通过与 print 模式相同的
运行时加载 extensions/MCP。JS 扩展 shim 仍未暴露可运行的
`Harness`；普通 `pir -p` 不会自动创建 durable 任务，完整的
chord 宿主、Cloudflare DO、`database`/`node` 门面、IndexedDB/FileSystem 接缝，
以及 JS shim 重新固定仍被推迟。一个可运行的外部 crate 示例是
`.play/lanes/lane-sdk-dev/apps/durable-probe/`（JSONL 打开、root + entries、fork、重开、撕裂行恢复、
文档迁移/checkpoint）。树内的 `examples/dev_durable_timers.rs` 是下面的最小宿主定时器示例
（`cargo run --example dev_durable_timers --no-default-features`）；`examples/dev_durable_reports.rs`
（`cargo run --example dev_durable_reports --no-default-features`）展示 `HarnessOptions.on_report` 与
定时器 report sink 的区别，以及 `TaskRuntime::set_timer` 的阶段生命周期。

```rust
use std::sync::Arc;
use pir::durable::session::transaction::EntryDraft;
use pir::durable::session::{ConversationOwnership, Session, SessionOptions};
use pir::durable::{Context, JsonlStorage, Storage};
use serde_json::json;

let ctx = Context::background();
let storage: Arc<dyn Storage> = Arc::new(JsonlStorage::open(&root).await?);
let session = Session::open(storage.clone(), SessionOptions::default());

let root_conv = session.create_root_conversation(ctx.clone()).await?; // id 1
let first = session
    .append_entry(
        root_conv.id,
        EntryDraft {
            kind: "user".to_owned(),
            model: Some(vec![json!({"role": "user", "content": "hello"})]),
            data: Some(json!({"text": "hello"})),
            head: None,
            edits: None,
        },
        ctx.clone(),
    )
    .await?;

// The child inherits entries up to `first`; its `parent` records (conversation, entry).
let child = session
    .create_conversation(
        ConversationOwnership::Ownerless,
        Some((root_conv.id, first.id)),
        ctx.clone(),
    )
    .await?;

// Resume: close both, reopen the same directory, and read the same ids/entries.
session.close().await?;
storage.close().await?;
```

读取使用表辅助函数，例如 `session.scan_entries(EntryQuery { conversation_id, min_entry_id: None,
max_entry_id: None, order: Some(ScanOrder::Ascending) }, limit, cursor, &ctx)`；重开后 `session.conversation(id, &ctx)`
返回该记录（包括 `parent`）。每个已提交批次都是一行 `main.jsonl` 标记。

**JSONL 恢复与限制。** 打开 JSONL 根目录时，会将未终止的最后一行截断到最后一个 `0x0a`，并
丢弃未确认的 sidecar 尾部；每个已提交的 entry/record 都会保留。`main.jsonl` 从不压缩。在
默认 `JsonlStorageOptions { fsync: false }` 下，保证的是进程崩溃一致性，而非断电
持久性；存储错误会使 session 失败，必须重开。调用方始终提供存储根目录 ——
该模块从不会读写 `~/.pi`。

**文档。** `Session::doc(resolved, definition, ctx, |draft| …)` 加载（必要时迁移较旧的已存储版本）、
应用编辑并原子提交。用
`CommonDocDefinition::session(kind, version)?.behaviour(initial, migrate, checkpoint_when)`（或
conversation/task 作用域构造器）构建定义，并用 `ResolvedAddress::new(kind, semantics, owner,
key)` 解析地址。版本变更即使没有操作也会存储一个 base；同版本变更存储 delta，除非
定义的 `checkpoint_when(&value)` 返回 true，此时会升级为 base。`migrate` 在 Rust 中为
`fn(from_version: i64, value: serde_json::Value) -> Result<serde_json::Value, DocumentError>`（上游为
`(value, fromVersion)`）。`Session::doc` 只携带身份：要让 `checkpoint_when` 被查询，需在 `SessionOptions.behaviours` 中安装
`DocBehaviours` 解析器（harness 会为其内置文档安装）；
没有解析器时不会运行任何谓词，但版本变更产生的 base 仍然生效。

**任务与定时器。** `Session::create_task`/`set_task` 存储任务状态机；定时器相关管线位于
`durable::timers`（`Timers`、`native_timer`），运行任务/阶段的调度器是
`durable::harness::Harness`（settings、registry、submissions、sleeping/wake）。较低层的 `Session` 内核
本身不运行任务。

两个 `define_task` 函数**不可互换**。`durable::tasks` 是
agent-hooks registry 存储的元数据表面：`TaskDefinition::define(kind, version, phases)` 加上
`tasks::define_task(definition)` 产生 registry token（`TaskDefinition { kind, version, phases }`），而非
阶段处理器。可执行定义用 `durable::harness::task::define_task(name, version,
initial).phase(...).build()` 构建；由 `TaskScheduler` 运行它们。

**宿主定时器（`HarnessOptions.timers`）。** 宿主提供 `SetTimer` 与 report sink；同一个 `Timers`
值同时供给调度器（sleep/wake）和 `TaskRuntime::set_timer`：

```rust
use std::sync::Arc;
use pir::durable::harness::{create_registry, Harness, HarnessOptions};
use pir::durable::timers::{SetTimer, TimerCallback, TimerCancel, TimerOptions, Timers};
use pir::durable::Context;

struct HostTimer;

impl SetTimer for HostTimer {
    fn set(
        &self,
        callback: TimerCallback,
        delay_ms: i64,
        options: TimerOptions,
    ) -> Option<TimerCancel> {
        if options.background {
            return None; // decline: background timers only free memory
        }
        // Arm `callback` after `delay_ms` with the host's own clock and return
        // its disarm token; `None` here would fall back to the native timer.
        // The host must tolerate a disarm after the callback already ran.
        let _ = (callback, delay_ms);
        Some(TimerCancel::new(Box::new(|| { /* disarm the host timer */ })))
    }
}

let report: Arc<dyn Fn(String) + Send + Sync> =
    Arc::new(|message| eprintln!("durable timer: {message}"));
let timers = Timers::host_timers(Some(Arc::new(HostTimer)), report);
let harness = Harness::open(
    storage,
    HarnessOptions {
        registry: Some(Arc::new(create_registry())),
        timers: Some(timers),
        ..HarnessOptions::default()
    },
    Context::background(),
)
.await?;
```

`Timers::host_timers(None, report)`（等价于 `Timers::native(report)`）直接使用原生定时器。
被拒绝的**前台**定时器会回退到原生定时器，report 闭包对每个 `Timers` 值接收一次
`HarnessOptions.setTimer declined a timer that paces work; using the native timer`；被拒绝的**后台**定时器
保持拒绝状态，且不会上报。`set` 内的 panic 与
`None` 完全一样处理。`TaskRuntime::set_timer(callback, delay_ms)` 是阶段内形式：调用结束时解除其装载的每个
定时器，结束后的调用会被拒绝，迟到的触发是 no-op。定时器的 `report` sink 与
`HarnessOptions.on_report` 相互独立，后者为 harness 失败接收 `(&str, &ReportInfo)`。当
省略 `HarnessOptions.timers` 时，调度器会用 report 闭包包装原生定时器，将
定时器回调失败路由到 `on_report`，形如 `ReportInfo::HostError { callback: HostCallback::SetTimer, .. }`
（`crates/pir-durable/src/harness/scheduler/mod.rs:1939-1961`；上游的 `hostTimers` 接线）；当提供了某个 `Timers` 值时，
其自身的 `report` 闭包是该消息的唯一 sink。当宿主在自己的线程上装载
回调时，该线程在调用它之前必须重新进入 Tokio 运行时（`Handle::enter()`）：
调度器唤醒路径调用 `tokio::spawn`，因此裸线程会 panic，提示“there is no reactor running”。
树内的 `examples/dev_durable_timers.rs` 端到端展示了线程 + `Handle::enter()` 的形态。

`examples/dev_durable_reports.rs` 断言两个 sink 保持独立：`runtime.report(...)` 以
`ReportInfo::TaskError` 到达 `on_report`，而固定的拒绝文本只到达定时器 report sink。
同一示例还展示了阶段作用域的 `set_timer` 生命周期：调用结束时解除定时器（`TimerHandle::is_cancelled()` 与宿主 cancel token 都会运行），
阶段结束后调用 `set_timer` 或 `report` 会返回 `TaskRuntimeError::Ended`。

## 1. 术语与不变量

- **session** 拥有一套 mutation line、conversations、entries、tasks、submissions 与 documents。
- **conversation** 是转写作用域，可以 fork 另一个；**entry** 是不可变转写记录；
  **task** 是附加到一个 conversation 上的 durable 状态机；**document** 是以
  base 加 delta 操作形式存储的可变 JSON 状态。
- **turn** 是一次助手响应及其发起的 tool call；**run** 是从
  被接纳的输入到最终答案的 turn 序列。

核心规则：session 原子提交不可变 entries、完整 task 记录与被跟踪 documents；只有
已提交状态可观察。

必需不变量（上游 §1，在 `session/` 中实现）：

1. 一次提交在每一处 record 与 document 写入之间都是原子的。
2. document 更新只有在其存储提交成功后才发布。
3. 每一处可见进度都是持久的；不存在易失的发布路径。
4. 外部副作用绝不在 mutation 事务内运行。
5. Entries 与 IDs 不可变，已提交写入后绝不复用。
6. document 草稿在其事务回调结束时被完全撤销。
7. mutation line 在存储结算与已提交状态采纳期间一直被持有；commit observer 同步运行
   仅为捕获不可变状态，document watcher 稍后在这些线外运行。
8. 存储错误对已打开 session 是致命的：它什么也不发布，必须重开。

## 2. 核心记录

IDs 与序列都是普通数字。`ConversationId`、`EntryId`、`TaskId`、`SubmissionId`、`DocumentId` 是
基于 `i64` 的品牌类型（`durable::ids::Id<K>`）；`Seq` 是独立的品牌，因此 ID 永远不会被用作 document commit
点。`ROOT_CONVERSATION_ID = 1`。

```rust
ConversationRecord { id, parent?: { conversation_id, at: EntryId }, owner?: { conversation_id, task_id } }
EntryRecord { id, conversation_id, kind, model?: Vec<JsonValue>, data?: JsonValue,
              head?: EntryId, edits?: Vec<ContextEdit>, by_task_id?: TaskId }
TaskRecord { id, conversation_id, kind, version, input, owner?, background,
             abort_requested, abort_reason?, abandon_on_restart?, started_at?,
             ended_at?, restarts?, state, memos? }
SubmissionRecord { id, conversation_id, request_id?, type: input|write,
                   status: queued|placed|done|unanswered, entry?, answer?, reason?, detail? }
```

`TaskRecord` 与 `SubmissionRecord` 还携带可选的 `trace`/`links` 字段（传播载体；
为空时省略，见 `crates/pir-durable/src/types.rs:533-552`）。

Conversation 历史父子关系（`parent`）与任务归属（`owner`）相互独立：`parent` 控制继承的
entries 与 documents；`owner` 记录任务归属，并将作用域连接起来以进行子树 abort 与 idle 遍历。

### 2.1 Entries 与上下文

活动转写是从最新适用的 `head` 到末尾的原始 entry 范围。上下文推导
（`harness::context::derive_context`）：

1. 找到截止点及之前、带 `head` 的最新可见 entry `H`；令 `from = H.head`（或当 `H` 不存在时为转写
   起点），并扫描从 `from` 到截止点的可见 entries。
2. 每个目标的最新 edit 胜出：`omit` 不贡献任何内容，`replace` 贡献其消息而不是
   目标的消息。若 `H` 存在，上下文 entries 为 `H` 后接非 head entries。
3. 保留每个位置性 system message 及其 tool/section 变更；将每个助手消息的 tool results 直接
   移到它之后，按 tool-call 顺序。
4. 为每个没有结果的 call 合成一个 error result；丢弃没有前置 call 的 results。
5. 排除无 model 的 entries，以及 stop reason 为 `aborted`、`error` 或 `deferred` 的助手消息。
6. 当只有 user messages 在它之前，或它就是基线时，将第一条 system message 移到最前面。

## 3. Documents

定义声明 `kind`（公开协议，永不改名）、`version`（正整数，访问时迁移）、
作用域（`session`/`conversation`/`task`）、历史（`latest`/`rewindable`）、fork 策略（`asOf`/`current`/`initial`）、
`initial()`、可选的 `migrate(from, value)` 与 `checkpoint_when(value)`。

- 版本变更即使没有操作也会存储一个 **base**。
- `checkpoint_when` 在组装期间运行一次，位于所有校验之后；为 true 时把 delta 转为 base。
- 退役是 `retiredAt` 时间戳；records 永不重用。已退役化身的观察者收到 `null` root
  替换，然后关闭。
- Fork 复制读取源的**已存储** base，且与定义无关：子方在
  fork 时不运行定义代码。

## 4. 事务与存储所有权

每个事务一个 commit 回调。在第一次 table 写入之前允许 table 读取；table 写入之后的任何 table 读取
都是 `ReadAfterWrite`。无论哪种方式，document 访问与 read-your-writes 都保持可用。事务
暂存 conversation 创建/fork、entry 追加、task 创建/替换、submission
创建/结算/放置，以及 document 草稿；结算时它要么中止每个草稿（回调或
组装失败），要么产生一个原子写入批次。

存储拥有原子性、全局 ID 所有权、不可变 conversation/entry 创建、每个地址一个活跃 document
化身、退役之前的内容以及分离值。session 拥有 mutation line；后端不增加
第二个面向调用方的 commit 互斥锁，但必须使一个已接纳批次具有原子性。

## 5. 任务

```text
state: pending | running | waiting { on, policy } | sleeping { until }
     | completing { outcome } | terminal { outcome }
outcome: completed { result } | failed { error, result? } | aborted { reason?, result? }
       | orphaned { reason } | faulted { error }
```

### 5.1 副作用三明治

```text
commit intent phase → perform the external effect → commit outcome or next phase
```

在 intent 阶段重开意味着副作用可能已经发生：阶段处理器安全重试、轮询
外部句柄，或记录中断。

### 5.2 终端任务

终端转换会原子地写入 terminal 记录、追加任何 result entries、退役每个 task 作用域
document，并解决该任务结算的任何 submissions。`startedAt` 在首次变为 `running` 时打上时间戳，
`endedAt` 在变为 `terminal` 时打上；两者都能跨越等待与重开而保留。

### 5.3 状态、abort 与归属

调度器串行预留可运行任务，然后在 session 线外运行处理器；每个任务一个内存内调用
持有其 abort controller 与 completion signal。Abort 协议：提交 `abortRequested`，发出信号并 join
活跃 run 调用，调度 abort 调用。Abort 是**自底向上**的：abort 调用只有在
任务的普通归属工作排空后才开始。

### 5.4 结构化并发

Tasks 与 conversations 形成一棵归属树。`T` 的**普通归属工作**是 `T` 之下可达的每个任务，
排除后台子树。两条规则：

- **Abort 向下流动。** 活跃所有者的取消意图会标记其普通归属工作；后台任务是
  边界。
- **归属工作不会比其所有者的完成活得更久。** 当普通归属工作仍活跃时提交的终端状态
  存储为 `completing`；一旦该工作排空，随后的最终 `terminal` 提交发生，基于提交的
  候选记录进行评估。

等待：阶段可以提交 `{ status: waiting, checkpoint, on, policy }`；wait-for 图中的环会被
拒绝，`failFast` 会标记 `on` 中每个其他活跃任务（已持有或已以非 `completed`
结果结束的那个保留自身结果），见 `crates/pir-durable/src/harness/scheduler/reconcile.rs:123-135`。

### 5.5 Sleeping、定时器与唤醒

阶段可以提交 `{ status: sleeping, checkpoint, until }`。任务不持有调用，在 harness 时钟到达 `until` 时从其
checkpoint 恢复；截止时间可跨越任意次重开而保留，abort 标记会提前结束
睡眠，且阶段内不存在 sleep。`Harness.wake()` 为自行装载唤醒的宿主报告 `{ active, at }`
（`onWake` / `resume()`）。

### 5.6 崩溃循环防护

Open 会统计每个因崩溃、驱逐或重置而中断的任务的重启次数（`restarts`）。达到 `restartLimit` 的任务
被停驻：以原因 `restart_limit` 阻塞，不运行，上报一次。`retryTask()` 会再次运行它。close 会将它停止的任务
写回为 `pending`，**不计入统计**。

## 6. Submissions 与 inbox

Submission 记录支撑可等待的宿主对象。接纳是 harness 内部的；边界放置排队的
submissions，run 任务结算它们答复的输入，排队项在 `pi.inbox` 中作为带标签的 input 或 write 项
等待。

边界表（上游 §6）：`postTools` 边界放置所有 writes 以及由
`steeringMode` 选择的 steer 项；`final` 边界放置 writes、steer 与 follow-up 项。仅显示的 write（`kind` + `data`）
会立即追加，除非位于排队的 reset 之后。`requestId` 在一个 conversation 内去重；
`afterFailedRun` 决定失败的 run 如何处理排在其后的输入（`keep`、`continue`、`withdraw`）；
目标早于活动范围起点的 head write 为 `stale`。

## 7. Extensions、hooks 与 tools

extension 是应用程序自有 registry 中具名的工具、提示小节、hooks、tool/section 包装器与任务定义的
捆绑；conversation 在其 `pi.agent` document 中按名称选择 extensions。Extensions 按请求
解析为 `Agent`：model、thinking level、提供的工具、可嵌套调用的工具、可延迟加载的
工具、提示小节与指令。

Tools 返回三个通道 —— 供模型的 `output`、供程序的 `structuredOutput`、供 UI 的 `details` —— 外加
diagnostics、usage 与 `control`（`addTools`、`terminate`、`handoff`）；工具声明一个 replay 策略（`safe` /
`unsafe`），决定被崩溃中断的执行是否重跑。

## 8. 内置任务

| kind | 职责 |
|---|---|
| `pi.generation` | 准备系统提示与工具，请求或轮询模型，重试，分类响应 |
| `pi.tool` | 校验、挂钩、执行、持久化 output 与 details，追加结果 |
| `pi.compaction` | 选择一段转写范围，总结，放置带 head 的摘要 |

内置 entry kinds：`pi.user`、`pi.assistant`、`pi.system`、`pi.tool-result`、`pi.reset`、`pi.compaction`。活跃
documents：`pi.agent`、`pi.live`、`pi.inbox`、`pi.provider`、`pi.usage`，以及 task 作用域的嵌套调用族。

## 9. 观察与视图

`documentState` / `watchDoc` 附加到一个化身并接收其确切的已提交修订。watch 从不
内联调用用户代码，也从不同时运行两个回调，并且在 100 个未投递帧之后用一次 root 替换
替换待处理后缀；版本变更以 root 替换形式到达，close 会结束每个状态与
watch。conversation 视图与任务图是仅从已提交发布内容进行结构化挂载的。

## 10. 存储契约

```rust
trait Storage: Send + Sync {
    fn commit(&self, writes: Vec<StorageWrite>) -> StorageFuture<Result<Seq, StorageError>>;
    fn mint_id(&self) -> StorageFuture<Result<i64, StorageError>>;
    // conversation / scan_conversations / entry / entry_in / find_latest_head_marker / scan_entries
    // task / scan_tasks / submission / scan_submissions / submission_by_request
    // find_document / document / scan_documents / close
}
```

有序扫描基于 cursor；cursor 按创建时的顺序继续，并拒绝要求另一种顺序的查询。ID 顺序：
升序为最旧优先；默认 entries 为最新优先，其他一切为最旧优先。`document.copy` 读取已提交的
批次前源状态，并持久化一个独立子 base；deltas 不能跨越
已存储的版本边界。

`StorageWrite::Task` 将其记录置于 `Arc<TaskRecord>` 之后（PIR-BIN-023）：事务暂存的
候选、组装好的批次与提交发布共享同一载荷，因此 task 提交永不深拷贝
input/checkpoint。序列化形式不变（serde `rc`），存储后端在需要自有行时
仍会克隆一次到自己的容器中。

### 10.1 失败

存储错误会结束 session：此后的每个调用与在途调用都以 `SessionFailed` 失败，不重试任何内容。
只有返回 `StorageRequestError` 的读取，或调用方上下文被中止的读取，才仅使该调用失败；close 之后的读取
以 `StorageError::Closed` 失败（`session/guard.rs:258`；`SessionClosed` 是可等待的结束类型，
而非错误）。

## 11. 后端

- **Memory** 是参考语义：它复制保留的 write 值与所有 read 结果。
- **JSONL** 先写 sidecar 记录，然后每次提交写一个 main 标记；无 `fsync` 时它只承诺
  进程崩溃一致性。恢复会移除撕裂的最后一行、丢弃未确认的 sidecar 尾部，并在任何不确定的追加失败时
  使后端中毒；`main.jsonl` 从不压缩。对该后端的 mmap/COW 评估（在一个 1.8 万行/8 MiB 的 `main.jsonl` 上测量）结论是 **mmap 未集成到恢复读取**：
  在现有流式读取器之上进行单趟恢复更快（mmap 墙钟 +48%，缺页 55×），且 Windows
  在有只读映射存活时无法截断；`Arc<Mmap>`+`Cow` 共享前缀快照仅在
  原型中验证（`session_manager` 的 tail-page/`load_entries_from_file_mapped` 读取器是
  agent-session 侧的 mmap 使用者，而非 `durable`）。

  durable store 目录**不是** session 目录：它保存 `main.jsonl`/`ids.jsonl`（durable 日志，
  而非 transcripts）与 `.task.lock`（store 声明）。因此 session 保留会直接拒绝 store 根
  且从不递归进入其中，所以 `pir sessions prune` 无法删除 `main.jsonl`、`ids.jsonl` 或
  `.task-session-path` 指向的 transcript。指针值在相对时针对指针自身所在目录解析；
  陈旧/悬空指针只保护它确切指名的路径（路径作用域），而不是它旁边的每个 session。

- **SQLite** 已实现（`crates/pir-durable/src/storage/sqlite/`），作为可选 `rusqlite`
  driver 之后的第三后端（以本 crate 的 `sqlite` feature 编译，`crates/pir-durable/src/storage/mod.rs:11-13`）；WAL 配
  `synchronous = NORMAL`，除非 `SqliteStorageOptions::fsync` 将其升级为 `FULL`
  （`crates/pir-durable/src/storage/sqlite/storage.rs:205-211`）。不在范围内：命名空间化 `prefix`、
  Cloudflare Durable Object 适配器、`database`/`node` 门面；完整 `packages/chord` 仍被推迟（仅 delta 子集），
  chord-lite 未排期。

## 12. Rust 偏差（有意，已记录）

每处偏差都在其所在代码中说明。

1. **`Storage` 没有 `Context` 参数。** 本地后端从不观察上游的 abandon 信号；已接纳的
   提交无论调用方是否取消都会结算。session 从不用 cancel 包装结算
   （`session/guard.rs`）。
2. **`mint_id` 返回原始数字。** 它在调用点被品牌化；泛型方法会破坏对象安全性，
   而 harness 持有 `Arc<dyn Storage>`。
3. **对象安全的装箱 future。** trait 返回 `StorageFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send +
   'a>>` 而非 `async fn`，原因相同。
4. **无 chord tracker。** 上游以 `O(changed)` 对每个 document 草稿做 diff；移植版保留已提交值，
   fork 出完整草稿，并在组装时用 `chord::diff_objects` 做 diff（对象形式；`diff_revisions` 是
   `Value` 包装器，由 harness JSON 辅助函数使用）。Op 词汇表完全相同，成本 `O(value)`，有界，
   因为活跃 documents 保持较小（tool-output 窗口由 `OutputLimits` 界定，默认 50 KiB / 2000 行，
   嵌套调用错误摘要上限为 500 字符，`harness/tool.rs:157`）。
5. **UTF-16 字符串单元。** `Truncate` 按 UTF-16 code unit 计数，differ 输出 UTF-16 长度，与
   `String.prototype.length`/`.slice` 一致；被拆分的代理对变为 U+FFFD（同一 slice 的有损解码）。
6. **不写 `~/.pi`。** 调用方提供存储根目录。
7. **零新增依赖。** serde、serde_json、thiserror、tokio 与 tokio-util 已在依赖
   图中（harness 另外使用已存在的 `futures-util`；SQLite 后端依赖可选的
   `rusqlite`，位于本 crate 自身的 `sqlite` feature 之后，`crates/pir-durable/src/storage/mod.rs:11-13`）。
8. **`env/**`、`images/**`、`testing/**`、`tools/**`、`codemode/**` 不在本次移植范围内。** pir 对后五个有原生
   等价物；SQLite 后端单独移植于 `storage/sqlite/` 下。
9. **JSONL 持久化已铸造的 ID（`ids.jsonl`）。** 上游 JSONL 只保留内存内水位线，因此已铸造但
   未提交的 ID 在重开后会再次发放（已对照 Node 验证：`first=2, second=2`）。pir 将每次
   铸造追加到 `ids.jsonl` 并从中播种水位线，因此 ID 所有权在重开后保持全局单调，
   与 SQLite 的 `durable_metadata.next_id` 一致。
10. **JSONL 的 `fsync` 也会刷新 main 标记。** 上游在追加标记前只刷新 sidecars；pir
    也刷新标记（每次提交多一次同步），这严格更强。
11. **JSONL 压缩活跃任务 sidecar。** 当另一条任务记录会使 `task-<id>.jsonl` 超过 32 KiB
    （`TASK_SIDECAR_COMPACT_BYTES`）时，sidecar 会被重写为其最新的完整记录；上游保留每条
    替换记录。恢复语义不变，因为任务记录是完整替换。
12. **SQLite 铸造持久化，submission request key 唯一。** `mint_id` 在返回前推进
    `durable_metadata.next_id`（上游只推进内存内计数器），且 schema 版本 3
    在删除较旧重复项后，将非唯一的 `(conversation_id, request_id)` 索引替换为部分唯一索引。上游为
    schema 版本 2。
13. **内置 documents 采用 agent-first 的暂存顺序。** `conversation_definitions()`
    （`crates/pir-durable/src/harness/documents.rs`）列出 `pi.agent, pi.live, pi.inbox, pi.provider, pi.usage`，因此新
    conversation 的这一次创建提交按该顺序写入它们；上游的 `conversationCreated`
    （`harness/harness.ts`）先暂存 `pi.live, pi.inbox, pi.usage, pi.provider`，然后通过
    `createAgent` 暂存 `pi.agent`。集合、集合铸造的 ids，以及每个定义语义都相同 —— 只有
    创建提交内的 `ordinal`（因而 doc sidecar 文件名 ↔ kind 的映射，例如
    `doc-2..doc-6.jsonl` 中哪个是 `pi.agent`）不同。没有任何东西会回读创建顺序。
14. **`pi.provider` 的 session id 以 UUIDv4 惰性铸造。** 上游的 `ProviderDoc.initial()` 每个化身调用
    `uuidv7()`，因此新 conversation 在创建提交中存储其 session id。pir 的
    `DocInitial` 是普通函数指针，无法捕获 conversation id，因此定义的初始
    值为 `{}`（`tests/suites/durable_harness_documents.rs:130-132`），id 稍后写入：
    `generation.rs:991` 在 generation 任务自己的提交中暂存 `uuid::Uuid::new_v4()`
    （`ensure_provider_session_id`），而 `Harness::provider_session_id` /
    `provider::mint_session_id` 为直接调用 harness 的调用方铸造 UUIDv7 形状的回退值。相同的 wire 字段
    （`sessionId`），相同的 first-writer-wins 语义；值的形状与其首次出现的提交不同。
    已对照上游 `1.4.0` 做 A/B 验证（`pi/s2` 与 `pir/round4` 场景根，2026-11-11）：pir 的创建
    提交将 `pi.provider` 存为 `{}`，上游存为 `{ sessionId: <uuidv7> }`。
