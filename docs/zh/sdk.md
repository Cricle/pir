# SDK

`pir::sdk` 是精选的 Rust 嵌入接口层：**构建** agent（显式端点、你已有的 provider、环境，或你自己的
`ProviderRegistry` + `Provider`——最后一种无需任何 `provider-*` feature）、**扩展**它
（闭包/带类型工具、内联 `AgentPlugin`、`on_event`、编译进二进制的 builtin），并**运行**它（`ask` 取文本，
`prompt` → `AgentOutcome`，或 `prompt_stream` → 带类型的 `SdkEvent` 流）。

## 快速开始

15 行，纯离线，无需 API key，也不碰 `~/.pi`。`with_registry` 直接派发到你的 provider；`hermetic()`
表示一次请求一个回答；`ask()` 直接返回文本。

```toml
[dependencies]
# Package `pir-sdk`; the library is still imported as `pir`.
pir-sdk = { path = "../pir", default-features = false, features = ["sdk", "sdk-testkit"] }
serde_json = "1"
tokio = { version = "1", features = ["rt-multi-thread", "macros"] }
```

```rust
use pir::sdk::testing::{text_message, ScriptedProvider}; // 换成你自己的后端
use pir::sdk::{AgentBuilder, SdkError};

#[tokio::main]
async fn main() -> Result<(), SdkError> {
    let (registry, model) = ScriptedProvider::registry(vec![text_message("Hello from the pir SDK.")]);

    let agent = AgentBuilder::new()
        .with_registry(registry, model)
        .system_prompt("You are a tiny offline example agent.")
        .hermetic()
        .build()
        .await?;

    println!("assistant: {}", agent.ask("Say hello.").await?);
    agent.shutdown().await?;
    Ok(())
}
```

这就是 [`examples/quickstart.rs`](../../examples/quickstart.rs) 原文。

**各部分的作用。** `with_registry` 跳过 `models.json`、catalog、auth 与环境。`hermetic()` 等于
`no_session()` + `no_compaction()` + `thinking_level(Off)`（之后再手动设置任一项仍然生效）。`ask()`
是 `prompt()` 加 `message_text()`；需要完整 `AgentOutcome` 时用 `prompt()`。`shutdown()` 中止进行中的
运行并拒绝后续 prompt。

**不再需要大栈包装。** `prompt()` 和 `prompt_stream()` 都把 session 跑在 SDK 自己的 16 MiB 工作线程上，
所以未优化的 Windows 构建也不会撑爆主线程栈；`#[tokio::main]` 就够了。

**用自己的 provider。** 已有 `Provider` 实现时，`.provider(arc)` 直接选用它（取第一个声明的模型），
`.provider_model(arc, "model-id")` 指定其中一个。构造自定义 `Model` 用 `pir::sdk::model(ModelSpec { .. })`，
不必再手写 30 个字段的字面量。

**测试替身。** `pir::sdk::testing`（feature `sdk-testkit`）提供 `ScriptedProvider`、`AbortableProvider`、
`text_message`、`tool_calls_message`、`user_texts` 和 mock `model()`——过去每个嵌入方都要从
`examples/common/mod.rs` 复制的那一段。

后续步骤，每个都是本仓库中可运行的示例：

| 后续步骤 | 示例 | 命令 |
|---|---|---|
| 工具 | [`tools.rs`](../../examples/tools.rs) | `cargo run --example tools --no-default-features --features "sdk,sdk-testkit,tools"` |
| 流式输出 | [`streaming.rs`](../../examples/streaming.rs) | `cargo run --example streaming --no-default-features --features "sdk,sdk-testkit"` |
| Sessions + 插件 | [`sessions.rs`](../../examples/sessions.rs)、[`plugin.rs`](../../examples/plugin.rs) | `cargo run --example sessions --no-default-features --features "sdk,sdk-testkit,session"`<br>`cargo run --example plugin --no-default-features --features "sdk,sdk-testkit"` |
| 跨进程的 session 生命周期 | [`session_lifecycle.rs`](../../examples/session_lifecycle.rs) | `cargo run --example session_lifecycle --no-default-features --features "sdk,sdk-testkit,session" -- start <root>`（然后 `continue` / `fork` / `inspect <jsonl>`） |
| 手动 compaction | [`session_compaction.rs`](../../examples/session_compaction.rs) | `cargo run --example session_compaction --no-default-features --features "sdk,sdk-testkit,session"` |
| 用内置工具做一次真实修复 | [`mini_coding.rs`](../../examples/mini_coding.rs) | `cargo run --example mini_coding --no-default-features --features "sdk,sdk-testkit,tools"` |

`scripts/run_examples.sh` 会运行整个离线集合；`examples/README.md` 列出每个示例，包括两个
需要网络的示例。

## 读取事件流

`prompt_stream*` 返回 `EventStream`：一个具体的、`Unpin` 的流，自带 `recv()`，所以 `futures_util`
是可选的。

```rust
let mut events = agent.prompt_stream("Explain this module.");
while let Some(event) = events.recv().await {
    if let Some(delta) = event.text_delta() {
        print!("{delta}");
    }
    if event.is_terminal() {
        break;
    }
}
```

`SdkEvent::kind()` 返回稳定的线上名称（`"turn_start"`、`"message_update"`、`"tool_execution_end"` …），
适合日志与"只处理几种、其余忽略"的消费者；`is_thinking()` 区分推理增量与正文。`#[non_exhaustive]`
枚举仍然支持穷尽 `match`，只是不再强制。

## Builder 参考

`AgentBuilder` 是消耗式 builder；以 `build().await` 收尾。

| 方法 | 作用 |
|---|---|
| `new()` | 空 builder。模型从环境解析；默认 compaction；默认 session 目录。 |
| `endpoint(Endpoint)` | 显式端点；从不查询配置。需要匹配的 `provider-*` feature（`Endpoint::new` 默认 128k 上下文 / 8192 最大 token）。合成的模型声明 `reasoning: false`，因此生效的 thinking level 始终为 `off`。不做 system prompt 发现（见注）。与 `model*`/`with_registry` 互斥。 |
| `model(pattern)` / `model_in_provider(provider, pattern)` | 针对 `~/.pi/agent/models.json`、内置 catalog 和已配置的 auth 解析裸 id、`provider/id` 或模糊模式（可选 `:thinking` 后缀）。system prompt 发现默认开启（与 CLI 一致）。与 `endpoint`/`with_registry` 互斥。 |
| `provider(Arc<dyn Provider>)` / `provider_model(provider, "id")` | 一步构建 registry：包装你的 provider（取第一个声明的模型，或指定 id 的模型）并直接派发到它。与 `with_registry` 同属免环境解析路径；provider 没有可用模型时 `build()` 以 `SdkError::NoModel` 失败。 |
| `with_registry(Arc<ProviderRegistry>, Model)` | 调用方提供的 registry 和模型；跳过环境解析。模型必须有非零的 `context_window` 和 `max_tokens`。这是唯一无需任何 `provider-*` feature 即可使用的模型路径。不做 system prompt 发现（见注）。与 `endpoint`/`model*` 互斥。 |
| `api_key(key)` / `thinking_level(level)` | 请求覆盖项：`api_key` 是无 key 端点的回退（`Endpoint::api_key` 优先）或覆盖已配置 auth / 请求的 level 默认取 settings 默认值，否则 `medium`，并在 `build()` 时被钳制到解析出的模型所支持的范围（非推理模型为 `off`）。 |
| `system_prompt(text)` / `append_system_prompt(text)` | 替换 system prompt（未设置时派生上下文 prompt，且总会构建；发现的上下文文件/skills 会追加到它），或以空行追加。显式的 `system_prompt` 会固定整个 prompt：不做发现，也不读 `PIR_SYSTEM_PROMPT_FILE`。单独使用时，append 作用于派生的 prompt；两者同时使用时，作用于那个显式 prompt。 |
| `discover_system_prompt(bool)` | 切换环境 `SYSTEM.md`/`APPEND_SYSTEM.md` 发现和 `PIR_SYSTEM_PROMPT_FILE` 读取。`model*` 默认开启；`endpoint`/`with_registry`/`proxy` 及显式 `system_prompt_files` 默认关闭。 |
| `system_prompt_files(SystemPromptFiles)` | 为派生 prompt 提供显式的 `SystemPromptFiles { system, append }`。`system` 优先于 `PIR_SYSTEM_PROMPT_FILE`/发现的 `SYSTEM.md`；发现的 `APPEND_SYSTEM.md` 先于 `append`；显式 `system_prompt` 仍然优先。 |
| `resource_loader(DefaultResourceLoader)` | 在首次运行前安装由所给 loader 发现的 skills 和 prompt templates（`CreateAgentSessionOptions::resource_loader` 的 builder 形式）。未设置 = 封闭，不做隐式发现；实际进行 skill 发现需要 `skills` feature。 |
| `cwd(path)` / `agent_dir(path)` | 工具执行和项目发现的工作目录（默认：进程 cwd）/ agent 自己的配置目录——`PIR_AGENT_DIR` 的按 agent 形式（D2），也是所有 agent-dir 作用域读取的来源；未设置时在 `build()` 时一次性解析进程环境；只解析一次且与构建绑定（D9）。见 "Agent directory identity"。 |
| `max_turns(n)` | 每个 prompt 的最大 loop 轮次（默认：1000；一个轮次是一次模型请求，而非一次 tool call）。 |
| `tool(name, description, schema, closure)` / `with_tool(Arc<dyn AgentTool>)` | 注册一个返回 `ToolResult` 的异步闭包工具（仅参数对象；`ToolContext` 需要 `with_tool`），或注册一个带类型的 `AgentTool`，其 `run` 接收 `&ToolContext`（`cwd`、`is_aborted()`、`update_channel()`、嵌套调用和 session 环境句柄）。 |
| `core_tools(bool)` | 注册内置编码工具（read/write/edit/bash/……；需要 `tools` feature 或单个 `tool-*` 叶子 feature）。默认禁用。未编译任何内置工具时，构建会以缺失 feature 的诊断使 `build()` 失败，而非静默地什么都不注册。 |
| `tools([...])` | 具有 CLI 语义的允许列表：纯名称和 `*` glob 替换默认集合（`?` 是字面字节，匹配区分大小写）；纯 `+name`/`-name` 修饰符列表从其中添加/移除。两种形式不得混用。 |
| `exclude_tools([...])` / `no_tools()` | 在默认集合（以及任何 `tools` 允许列表；未匹配项忽略）之上应用拒绝列表 / 声明且不执行任何工具。 |
| `on_event(name, closure)` | 每次调用一个插件：观察/转换统一派发事件（`input`、`before_agent_start`、`tool_call`、`tool_result`、`session_start`、`model_select`、`thinking_level_select`、`turn_end`、`agent_before_settle`、`session_before_compact`/`fork`/`switch` 等）。闭包接收 `&mut serde_json::Value`，可返回 `()` 或 `PluginEventOutcome`。handler 按注册顺序运行。 |
| `with_plugin(Arc<dyn AgentPlugin>)` | 附加一个完整的 Rust 插件（tools、commands、event handlers）。 |
| `builtin(name)` / `builtins([...])` | 附加一个编译进二进制的 builtin（`"subagent"`、`"mode"`、`"foreman"`、`"plan"`、`"phone"`、`"tool-repair"`、`"tool-search"`、`"todo"`、`"memory"`、`"mcp"`、`"context-mode"`、`"codemode"`）。带 `builtin:` 前缀的名称与裸名称等价。`tool-search` 仅面向模型，其 `tool_search` 工具默认不活跃：还需加上 `.tools(["+tool_search"])`（exposure 随后即为模型的调用接口）；deferred 工具按需加载。 |
| `extension_paths(paths)` / `only_builtin(bool)` | 从文件或 `builtin:<name>` 伪路径加载 JS extension（需要 `extensions`）/ 仅保留 `builtin:<name>`：磁盘路径被忽略并输出一条诊断，无 QuickJS actor（CLI `--only-builtin` 的形态），无默认注入——用 `builtin()`/`builtins()` 附加 builtin。 |
| `proxy(ProxyProvider, Model)` | 通过应用代理服务器路由请求。在私有 registry 中注册 provider，并像 `with_registry` 一样精确固定模型（两者互斥，且都与 `endpoint`/`model*` 互斥）。 |
| `hermetic()` | 预设：`no_session()` + `no_compaction()` + `thinking_level(Off)`。一次请求、一个回答、进程外无状态。之后再手动设置任一项仍然生效。 |
| `session(SessionMode)` / `no_session()` | `DefaultDir`（默认）、`Dir(path)`、`Existing(path)` 或 `None`（`SessionMode::None`，内存中）；持久模式写入上游 JSONL 格式（pi 与 pir 共享 session 文件）。 |
| `compaction(config)` / `no_compaction()` / `retry(max_retries, max_retry_delay_ms)` | 调整/禁用阈值 compaction / transport 重试覆盖（`None` 字段保持 transport 默认值）。这仅是 HTTP transport 预算：它不驱动 session 的 agent 级自动重试（`AutoRetryStart`/`AutoRetryEnd`），后者完全像上游 `AgentSession._prepareRetry`/`getRetrySettings` 一样遵循 `retry` settings（`enabled`、`maxRetries`、`baseDelayMs`、`maxAgentDelayMs`）；自定义/合成 provider 绕过 transport，因此永远看不到这个预算。 |
| `tool_hooks(ToolHooks)` / `shared_tool_hooks(Arc<ToolHooks>)` | 为每次运行安装按工具的 `beforeToolCall`/`afterToolCall` 包；共享形式可在多个 agent 间复用，并可在运行时通过 `Agent::set_tool_hooks` 替换。 |
| `build()` | 解析模型并组装 agent。所有模型/限制/builtin/extension 校验失败都会在此处浮现。 |

模型设置是互斥的：`endpoint`、`model`/`model_in_provider` 和 `with_registry` 中超过一个会以
"conflicting model configuration" 使 `build()` 失败；`endpoint` 和 `with_registry` 还会拒绝零
`context_window`/`max_tokens`。

**Extension 加载错误。** `extension_paths` 是严格的——失败绝不会产生一个静默
不完整的 agent。`build()` 会把每个输入映射到 `AgentBuilder::extension_paths` rustdoc 中列出的
相同错误：

| 输入 | `build()` 结果 |
|---|---|
| 加载或解析失败的磁盘 JS | `SdkError::Extension`（消息中指出路径） |
| 未编译进本构建的 `builtin:<name>` | `SdkError::Other`（`Unknown built-in extension: …`） |
| 不存在的路径 | `SdkError::Extension`（消息中指出缺失的路径） |
| 设置了 `only_builtin(true)` 时的任何磁盘路径 | 在加载前被忽略（一条 `[ext]` 诊断）；构建成功 |

底层 `create_agent_session` 工厂没有 `only_builtin` 便捷开关：
`CreateAgentSessionOptions` 接收一个已加载的 `ExtensionHandle`，与上游一致。想要相同策略的宿主
应先调用公共的 `plugins::filter_builtin_paths` +
`agent_session::load_extension_runtime_strict`，然后再构造 session（这是记录在案的设计
事实，而非 API 变更）。

**System prompt 发现。** 派生 prompt 仅在环境解析的 `model*` 路径上默认读取 `PIR_SYSTEM_PROMPT_FILE` 并发现
`SYSTEM.md`/`APPEND_SYSTEM.md`；`endpoint`、
`with_registry` 和 `proxy` 保持封闭，除非 `discover_system_prompt(true)`/`system_prompt_files(..)`
另有要求。显式的 `system_prompt` 总是优先。

### Agent directory identity

`agent_dir(path)` 是 `PIR_AGENT_DIR` 的按 agent 等价物，也是两个具有**不同** agent
目录的 agent 能在同一进程内运行的原因（D2）：

```rust,no_run
# async fn example() -> Result<(), pir::sdk::SdkError> {
let a = pir::sdk::AgentBuilder::new().agent_dir("/tmp/agent-a").no_session().build().await?;
let b = pir::sdk::AgentBuilder::new().agent_dir("/tmp/agent-b").no_session().build().await?;
assert_ne!(a.agent_dir(), b.agent_dir());
# Ok(())
# }
```

该目录**只解析一次**，在 `build()` 时：取 builder 的值，否则 `$PIR_AGENT_DIR` /
`$PIR_CODING_AGENT_DIR` / `$PI_CODING_AGENT_DIR`，否则 `~/.pi/agent`；`Agent::agent_dir()` 报告它。所有
agent-dir 作用域的读取都使用它——`settings.json`、`models.json`、`auth.json`、builtin 门控、`subagent`
的 `agents/` 发现目录、`mcp` 日志/auth/全局配置、`codemode` 配置、远程 catalog 的 `models-store.json`
缓存，以及 `SessionMode::DefaultDir` 的 session 根。`!command` 结果以 `(agent dir, command)` 为键；
其他所有缓存在设计上保持进程全局。

有两个限制是刻意的：**与构建绑定**——之后更改 `PIR_AGENT_DIR` 绝不会重新指向一个活动 agent，且
`Agent::session_dir()` 保持在构建时的位置（session 属于其创建时的目录和 cwd，D9；
要更改其一，请构建新的 agent，而 `attach_session(path)` 可在任意位置打开显式文件）；以及
**进程全局开关仍保持全局**——`PI_OFFLINE`、`PI_CATALOG_BASE_URL`、
`ANTHROPIC_BASE_URL`/`ANTHROPIC_MODEL` Claude Code 兼容层、`PIR_CODEMODE_MEMORY_MB` 以及 provider
API-key 变量描述的是进程而非 agent；显式目录的环境加载器不会重新应用
Claude Code 兼容层。

## 事件

`Agent::prompt_stream` 通过有界通道产出 `SdkEvent`：中间投递是 best-effort（慢速
消费者绝不会阻塞运行；通道满时丢弃事件），而终止事件（`AgentSettled`、
`AgentOutcome`，以及被拒绝 prompt 的 `PromptRejected`/`AgentSettled` 对）在 settle 之后以背压发送，
因此活动的接收方总能观察到它们。该枚举是 `#[non_exhaustive]`。

下表是本树完整的变体列表（34 个变体）。“Turn” 字段是
底层 agent-loop 运行的从 1 开始的索引；一个 prompt 可能多次运行 loop（`agent_before_settle` 续接、溢出
恢复），而 `AgentSettled` 关闭整个 prompt 运行，而非每个 loop 运行。

| 事件 | Payload |
|---|---|
| `TurnStart` / `TurnEnd` | `turn_index`；`TurnEnd` 还带 `message`（完成该轮次的 assistant 消息）和 `tool_results`（本轮次的 tool-result 消息，按源顺序；无 tool call 时为空）。 |
| `MessageStart` / `MessageEnd` | ——（assistant 消息流开始了）/ `message`：已完成的 `AssistantMessage`。 |
| `MessageUpdate` | `delta`、`thinking`（推理 delta 时为 `true`）。 |
| `TranscriptMessageStart` / `TranscriptMessageEnd` | `turn`（`0` = 该运行的起始 prompt/preamble）、`message`：进入 transcript 的非 assistant（system/user/developer/toolResult/custom）`Message`；`End` 是 handler 替换后的最终消息（若有）。 |
| `ToolCallStart` / `ToolCallDelta` / `ToolCallEnd` | `turn`、`content_index`（一个 tool-call 块开始了 / `delta` 中一个原始 JSON 参数片段），以及解析完成的 `tool_call`（`ToolCall`）。 |
| `MessageDone` | `turn`、`reason`（`TerminalReason`）、`message`：provider 完成的 assistant 消息；在 `MessageEnd` 之前 emit。 |
| `MessageError` | `turn`、`reason`（`ErrorReason`）、`message`：provider 流失败（`error`/`aborted`）；在 `MessageEnd` 之前 emit。 |
| `ToolExecutionStart` / `ToolExecutionUpdate` / `ToolExecutionEnd` | `call_id`、`tool_name`、`parent_call_id`、`args`（模型的参数对象；不可用时为 `null`）；`Update` 还带 `tool_call_id` 和工具定义的 `partial` JSON（`{content, details, isError}`）；`End` 还带 `is_error`、`duration_ms` 和 `result`（上游 `AgentToolResult` wire 形状）。 |
| `Compaction` | ——（阈值 compaction 运行了）。 |
| `QueueUpdate` | `steering: Vec<String>`、`follow_up: Vec<String>`：push、排空或清空之后的完整待处理文本。 |
| `CompactionStart` / `CompactionEnd` | `reason`（`"manual"`、`"threshold"`、`"overflow"`）；`End` 还带 `result: Option<Value>`（上游 `CompactionResult` wire 形状）、`aborted`、`will_retry`、`error_message: Option<String>`。 |
| `EntryAppended` | `entry`：被追加的 `SessionEntry`，为其上游 wire 形状。 |
| `SessionInfoChanged` | `name: Option<String>`（被清除时为 `None`）。 |
| `ThinkingLevelChanged` | `level`：生效的新 level 的 wire 形式（`"low"`、`"high"` 等）。 |
| `HistoryTrimmed` | `dropped_messages`、`retained_messages`、`max_messages`、`max_tokens`、`reason`（`"messages"`/`"tokens"`）、`total_dropped_messages`：一次临时历史上限裁剪（无存储 agent）。 |
| `BashExecutionUpdate` | `id: Option<String>`、`delta`：一次 loop 外 bash 执行的一个流式块。 |
| `AutoRetryStart` / `AutoRetryEnd` | `attempt`、`max_attempts`、`delay_ms`、`error_message` / `success`、`attempt`、`final_error: Option<String>`。 |
| `SummarizationRetryScheduled` / `SummarizationRetryAttemptStart` / `SummarizationRetryFinished` | `attempt`、`max_attempts`、`delay_ms`、`error_message`；`AttemptStart` 还带 `source`（`"branchSummary"`/`"compaction"`）和 `reason: Option<String>`（compaction 触发器）。 |
| `BackgroundToolEnd` | `call_id`、`tool_name`、`parent_call_id`、`is_error`、`duration_ms`、`output`、`images: Vec<ImageContent>`、`details: Option<Value>`、`structured_content: Option<Value>`、`usage: Option<Usage>`。 |
| `PromptRejected` | `message`：prompt 为何从未启动。 |
| `AgentEnd` | `messages`：该底层 loop 运行追加的每条消息，按顺序；`will_retry`：session 是否会重新运行 loop。非终止。 |
| `AgentOutcome(Box<AgentOutcome>)` | 完整的终止性 `AgentOutcome`；仅由 `prompt_stream_with_outcome` 发出，紧接在 `AgentSettled` 之前。 |
| `AgentSettled` | `aborted`：终止事件；之后不再有事件。 |

一次单轮文本运行是：

```text
TurnStart → MessageStart → MessageUpdate* → MessageDone → MessageEnd → TurnEnd → AgentEnd → AgentSettled
```

一次 tool-calling 轮次会在 `MessageEnd` 和 `TurnEnd` 之间插入 `ToolExecutionStart → ToolExecutionUpdate* → ToolExecutionEnd`；
增量参数帧在消息流期间以 `ToolCallStart → ToolCallDelta* → ToolCallEnd` 到达。下一轮往返以新的 `TurnStart` 开始；
`Compaction` 在受影响的 `TurnStart` 之前。从未启动的 prompt 会产生 `PromptRejected` 然后 `AgentSettled`，
且 `prompt_stream` 总是以 `AgentSettled` 终止（终止事件绕过 `prompt_stream_with` 过滤器）。

session 级变体（`QueueUpdate`、`CompactionStart`/`CompactionEnd`、`EntryAppended`、
`SessionInfoChanged`、`ThinkingLevelChanged`、`BashExecutionUpdate`、`BackgroundToolEnd`、三个 summarizer
重试事件）是 `SessionEvent` 经由 `SdkEvent::from_session_event` 的投影；`AutoRetryStart`/`AutoRetryEnd`
投影 transport 重试。`SessionEvent::AgentSettled` 映射为 `None`：流的唯一终止性 `AgentSettled` 由
运行驱动器 emit。

`AgentSettled` 是 **session** 的 settle（上游 `agent_settled` 对 `agent_end`），而非一次 loop 运行的结束：
当 `agent_before_settle` handler 或溢出恢复发出另一次 provider 请求时，那些事件先流式输出，
且恰好一个 `AgentSettled` 关闭流；`prompt_stream_with_outcome` 的终止性 outcome 同样
属于最后的 loop 运行。

流只暴露事件；`ToolExecutionEnd.result` 携带已完成的 `AgentToolResult` wire 值，报告型工具
通过 `ToolExecutionUpdate.partial` 呈现进度。需要带类型的终止性 outcome 和
tool-result 消息时，请使用 `prompt` 或 `prompt_stream_with_outcome`。

### 事件订阅

prompt 流只在该 prompt 运行期间观察事件。若要观察运行之间的事件，或
用 `prompt()`（没有流）驱动 agent，请在 agent 上订阅：

```rust
use pir::sdk::{SessionEvent, SdkEvent};

agent.on_session_event(|event| {
    // Raw session event (same values a raw `AgentSession` emits).
    if matches!(&event, SessionEvent::EntryAppended { .. }) { /* mirror */ }
    // Typed SDK projection; `None` only for `SessionEvent::AgentSettled`.
    let _ = SdkEvent::from_session_event(&event);
});
```

handler 在 emit 它的任务上同步运行；繁重工作交给 channel 或线程。订阅存续
于 session 的整个生命期。使用原生 `AgentSession` 时，直接使用 `AgentSession::on_session_event`。

## Agent 参考

`Agent` 克隆开销很低；克隆共享同一个 session。prompt 运行由 session 串行化——请用
`steer`/`follow_up` 排队工作，而非启动并发 `prompt`。

session 文件是单写者：`attach_session` 不会在独立的 `Agent` 实例之间加锁或合并
（与上游 pi 的 `SessionManager` 一致，后者假定一个进程拥有一个文件）。两个 agent 附加到同一
路径时都会追加完整的 JSONL 行——日志绝不会失效——但各自保留自己的 leaf，因此这些行
形成兄弟分支，后续读取方只投影活动分支：来自另一写者的消息仍留在磁盘上，
但不在 `transcript()` 中——整历史读取会把分页管理器扩宽到完整驻留（见下方的
容量契约），但它仍然只投影活动分支，绝不会合并兄弟分支。
在应用层协调写者（每个 session 文件一个 agent，
或用 `shutdown` + 新的 `attach_session` 移交 session）。

**长生命周期 sessions（容量契约）。** 持久化的 SDK session 可以通过
`live_session_tail(bytes, entries)` 选择启用有界驻留尾部：在 prompt 之间它只保留
最新预算的 JSONL 驻留，下一次 prompt 的模型
上下文是那个驻留尾部加新轮次（更早的历史留在磁盘上，直到整历史读取才会发送）。默认
是上游的整 transcript 驻留（`without_live_session_tail()`，也是 builder
默认值）；`SessionMode::None` 不受影响。仅追加的文件
绝不会被重写；`transcript()`、`transcript_json`、
`session_stats()` 以及分支/标签操作等整历史读取会扩宽或流式处理前缀，因此
它们保持完整。代价是超出预算的 session 每次 prompt 需一次 transcript 解析/构建，
而非保留每个已解析条目。

R48 同类对比（debug，每轮 4 条消息：user + assistant tool call +
tool result + assistant，500 轮，不保留 provider 请求）：`live_session_tail(64 KiB, 128)` 结束时 35-38 MiB，预热后斜率
约 0.001 MiB/轮（R²=0.07，平坦）；相同 payload 在
`without_live_session_tail()` 下结束时 109-114 MiB，斜率 0.165 MiB/轮
（R²=0.98）。两组 session 文件大小相同（约 750 KiB）；live
分支最后的 `agent.transcript()` 仍返回完整的 2016 条消息 /
2017 行。长期运行的服务推荐：64 KiB/128 条（约
32 个四条消息轮次的模型上下文）；若更早上下文的回忆很重要，可向上调整。

R50 1000 轮复检（相同 harness）：live 结束时 36.3 MiB（峰值 37.8），
预热后斜率 -0.002 MiB/轮（平坦，R²=0.73）；full 结束时 188.6 MiB，
斜率 0.160 MiB/轮（R²=0.9935）；两个 session 文件均约 1.5 MiB，磁盘上
有完整 transcript（4002/4032 行），通过 `transcript()` 亦然
（4001/4031 条消息）。live 分支多出的 30 条消息是每次重新挂载时 emit 的 `toolsAdded`
system 条目。R56 在 R55/R56 快照工作之后重跑了同样的 1000 轮浸泡（PIR-SDK-017 已关闭）：live 34.05 MiB 平坦
（-0.00140 MiB/轮），full 101.78 MiB 为 +0.06337 MiB/轮（斜率 -60.5%——
默认驻留中每次 prompt 重序列化的份额消失了；默认路径按设计仍是线性的，因此 `live_session_tail` 仍是
有界方案）。

R51 live-tail + 手动 compaction（300 轮，每 100 轮 `agent.compact()`）暴露了
compaction 节奏的锯齿：r100 36.5 -> r200 48.7 MiB
（+0.131 MiB/轮，R²=0.925），compaction 后降至 37.1 MiB，而
相同的无 compaction 对照组保持在 35-36 MiB。R52 修复了原因
（PIR-SDK-024）：`trim_resident_tail` 现在把最新的 compaction 条目作为
额外的 **ANCHOR** 固定，与受条目上限约束的尾部并列，而非拒绝裁剪，因此
checkpoint 摘要保留在 prompt 上下文中，而被摘要的前缀被丢弃。修复后同样的 300 轮分支：
最终 37.8 MiB / 峰值 37.9，区段 r100-r200 +0.002 MiB/轮（R²=0.02）——与 36.3 MiB
无 compaction 对照组并列的平台期；compaction 历史（3 行）、`transcript()`、resume 和
fork 保持正确。手动 compaction 宿主不再需要在两次 compaction 之间使用旧的
完整驻留预算（约 0.13 MiB/轮）；按设计，checkpoint 会
超出配置的条目窗口一条。

发布部署预算（R26，证据
`.play/evidence/lane-sdk-dev/round26-release-1000/`）：相同的 live-tail +
compaction 形态，在 release GNU 二进制上（160 字节 payload，真实
tools/builtins，0 错误 / 0 守卫触发）测得 1000 轮后单个 agent 稳态 24.79 MiB /
整历史导出峰值 29.72 MiB（+0.0028 MiB/轮，102 ms/prompt），两个租户 × 1000 轮为稳态
31.32 MiB / 导出峰值 41.75 MiB（+0.00205 MiB/prompt——第二个租户
增加约 6.5 MiB，而非第二份历史）。建议的契约式进程
预算：当整历史 `transcript()` 导出属于请求路径时，单 agent **36 MiB**，
双 agent **56 MiB**（导出峰值加
约 20–35% 余量）。这些预算适用于 live-tail +
周期性 compaction 部署；默认的整历史驻留则应按
下方 debug 形态的预算估算。

**整历史读取会扩宽驻留尾部。** 即使设置了 `live_session_tail`，`transcript()`、
`transcript_json()` 和原生 session 的 `full_messages_json()` 也会物化
完整历史：该次读取的驻留窗口会增长到整个 session，且进程分配器随后会保留与历史规模成比例
的高水位，因此 RSS 可能不会立即回落到平台期。在 support-bot 应用上测量：对一个 2,824 条消息的 live-tail session
执行一次 `transcript()` 使 RSS 从 29.9 MiB
升至 80.4 MiB；下一次容量守卫采样（100 轮后，第 725 轮/
1000）读到 80.4 MiB，触发了 64 MiB 守卫，尽管稳态
曲线是平坦的。请把这些读取视为按需的导出/调试操作，而非
请求路径或监控工作：从 session 文件的字节/行数（或 `session_stats()`，它流式处理前缀而不
扩宽）监控 session 健康，并让 transcript 读取远离馈送给容量守卫的采样循环。PIR-SDK-025（R52 中修复）：整历史读取会扩宽
`is_live_trimmed()` 和通用 `is_paged()` 管理器，因此恢复后首次
`transcript()`/`transcript_json()`/`full_messages_json()` 对
>1,024 条目的 session 返回完整历史（验证为 1210，而非 1024）。
R53：`transcript()` 和续接/cache-warm 重建现在使用
`SessionManager::build_session_messages`——相同的 leaf-path/retention/
context-edit 遍历和唯一必需的 `Vec<Message>` 物化，不含
按条目的 `ProjectedSessionEntry` provenance vec（每个保留条目一次 `Arc` 递增 + 一个 `Range`）。在 1,212 条消息的 R53 session 上探测：每次调用分配
7,364 -> 6,160（-16.4%），分配字节 1.284 MB -> 1.246 MB（-3.0%），
墙钟不变（2.5 -> 2.5 ms/调用）；剩余字节是公共 `Vec<Message>` API 必须返回的
拥有型消息。需要按条目 provenance 的调用方仍可使用 `build_session_projection`。
R54 测量了 8,000 条消息 session（4.27 MB）上的拥有型结果成本：
`transcript()` 26.7 ms/调用，28.1k 次分配调用，每次调用分配 7.60 MB
（约 950 B/消息；约 3.3 us/消息）；`transcript_json()` 105 ms、200k 次分配、
17.9 MB/调用；`full_messages_json()` 108 ms、200k 次分配、18.0 MB/调用。这些
是导出/调试读取，而非轮询 API：监控请使用 `message_count()` 或
`session_stats()`。一个 mmap/COW 原型（只读 `Mmap` +
`Vec<u32>` 行偏移；`Arc<Mmap>`/`Arc<[u32]>` 共享前缀）移除了
整文件堆缓冲（Private Bytes +0 对 `fs::read`+`String` 的 +4.54 MB，
不过 Working Set 会获得可回收的映射页），且 10,000 个共享
前缀视图花费 0 次堆分配；它尚未集成到公共
API 中。
mmap 在 `session` feature 内部已经是承重的，只是不在这个
公共接口面上：完整 session 加载器
（`SessionManager::load_entries_from_file_mapped`）和分页尾部读取器
（`session_manager::tail_page`）都以只读方式映射 JSONL 并解析借用的
行，因此打开大 session 不会复制文件；设置
`PIR_DISABLE_SESSION_MMAP` 会强制使用流式参考加载器以进行
前后测量。原型增加的内容（也是 PIR-SDK-028
追踪的内容）是一个可复用的拥有型 `Arc<Mmap>` 快照，供在 prompt 路径之外反复
扫描/导出大文件的宿主使用。Durable 内核是独立的：
对其 JSONL 后端的 mmap 评估结论是 mmap 未集成到
恢复读取中（见 `docs/durable-spec.md` §11），而 TUI 的 spill 预览
确实会映射 spilled 文件（见 `docs/tui.md`）。
R55（PIR-SDK-027 已修复）：每次 prompt 的 `ctx.sessionManager` 快照推送
不再物化三棵 transcript 大小的 JSON 树。`entries` 聚合
保持为唯一的共享 `Arc<Value>`；`projection`（`buildSessionProjection()`）
和 `branch`（`getBranch()`）快照字段现在是**预渲染**的 JSON 文本
（拼接借用的按条目视图 / leaf-path 条目——wire 形状逐字节相同，由单元测试
固定），条目树文本则以扁平 arena 中的分裂按节点结构缓存在：仅追加的 session 只拼接新
条目的片段并通过一次拼接重新渲染（无 `tree()` 深克隆，
不重序列化现有条目）；分支/fork/标签/裁剪变更则回退到
完整渲染。相同的 100×5 TUI 加载（500 次 tool call、802 个条目）：
带 session 的 RSS 增长 +85.8 MB → +49.1 MB，而 `--no-session` 从 +46.7 →
+42.1 MB，因此 session 快照归因从 39.1 MB 降至 7.0 MB
（证据 `.play/evidence/lane-sdk/round55-027-fix/`）。快照仍然
在每次 append 时重建（指纹必须移动——push 反映
新尾部）；变化的是每次重建的成本：一个聚合 `Value` 加
字符串拼接，而非三棵 `Value` 树加整森林
重序列化。
R56 增加了按条目的投影片段缓存
（`ProjectionEntryFragments`）：仅追加的 push 只序列化新
条目并拼接缓存的文本，因此在同一个 8,000 条消息
探针上每次 push 的墙钟从约 519 ms 降至约 333 ms（-36%；分配 -3.1%——剩余的约 200k 是
原生 `entries` 聚合契约，每次 push 一个 `Arc<Value>`，已记录的底线）。
R56 之后相同的 100×5 TUI 加载：带 session 墙钟 65.3 s → 45.0 s（R55 的墙钟
回归消失），归因 15.7 MB（证据
`.play/evidence/lane-sdk/round56-027-cache/`）。

在此界限之前（以及使用 `without_live_session_tail()` 时），`SessionManager`
保留整个活动 transcript 驻留（上游 `fileEntries` 设计）：
RSS 随单个 session 中的消息数增长，而非随磁盘 I/O 增长——
在带真实 tools/builtins 的 debug 构建上测量，每轮 4 条消息在 R55 之前的快照路径上花费
约 0.17 MiB/轮（`--no-session` 为 0.036 MiB/轮，`--no-tools` 为 0.095；1000 轮 session 文件仅
2.14 MB）。在 R55/R56 快照工作之后，相同的默认驻留 harness
测得 **+0.063 MiB/轮**（1000 轮时最终 101.8 MiB），因此预算
约 0.06-0.17 MiB/轮（debug；取决于 payload 和构建——带真实 tools/builtins 的 R44
support-bot 形态保持其自己的约 0.17 预算），并
每 N 轮（例如 200）回收一次 session/agent，或用 `attach_session` 重新打开
文件。有界 live-session 实现已在 PIR-SDK-018 中验证（R56 1000 轮分支：live `live_session_tail(64
KiB, 128)` 34.05 MiB 平坦，-0.001 MiB/轮；full 默认驻留 101.78
MiB，+0.063 MiB/轮）。

| 方法 | 作用 |
|---|---|
| `ask(text)` | `prompt(text)` 加 `message_text()`：只返回回答字符串（工具专用或错误结束时为空）。 |
| `prompt(text)` / `prompt_with_images(text, images)` / `prompt_boxed(text)` | 运行一次 prompt 并返回 `AgentOutcome`（无 `SdkEvent` 流）；images 会追加到起始 user 消息；`prompt_boxed` 是 `prompt` 的显式装箱形式 `Pin<Box<dyn Future<...> + Send + '_>>`。运行在 SDK 的 16 MiB 工作线程上执行，调用方栈大小无关。 |
| `prompt_stream(text)` / `prompt_stream_with_images(text, images)` | 返回 `EventStream`（具体的、`Unpin` 的 `Stream<Item = SdkEvent>`，自带 `recv()`/`try_recv()`），可选带图像附件。丢弃流会分离观察者；运行继续。 |
| `prompt_stream_with(text, filter)` / `prompt_stream_with_outcome(text)` | 同 `prompt_stream`，但丢弃 `filter(&SdkEvent)` 为 `false` 的中间事件（过滤器在 loop 线程上运行；终止事件和 loop 外的 session 级事件——`queue_update`、compaction 生命周期、entry/session/thinking/retry/background——会绕过它），或在 `AgentSettled` 之前立即加上 `SdkEvent::AgentOutcome`。 |
| `set_event_channel_capacity(n)` / `event_channel_capacity()` | 调整（钳制到至少 1）或读取下一次运行使用的有界流通道容量（默认 1024）。 |
| `steer(text)` / `follow_up(text)` | 排队一条 steering 消息（在下一次模型请求之前投递）或一条 follow-up（在当前轮次序列之后投递）。 |
| `abort()` / `compact()` | 中止进行中的运行（以 aborted settle；运行之间为空操作）/ 立即 compact，返回 `CompactionResult`。 |
| `is_streaming()` / `is_idle()` / `wait_for_idle()` | 运行状态；`wait_for_idle` 轮询直到没有 prompt 运行在进行中。 |
| `pending_message_count()` | 已排队但尚未投递的 steering 加 follow-up 消息数。 |
| `tools()` / `take_notifications()` | 下一次运行声明的工具（`ToolInfo { name, description, parameters }`，已排序；排除 hidden/deferred）/ 排空展示类 extension 通知（无头宿主）。 |
| `on_session_event(handler)` | 订阅 loop 外的 `SessionEvent`（`QueueUpdate`、`CompactionStart`/`CompactionEnd`、`EntryAppended`、`SessionInfoChanged`、`ThinkingLevelChanged`、`BashExecutionUpdate`、重试、`BackgroundToolEnd`、`AgentSettled`）；用 `SdkEvent::from_session_event` 投影。见 "Event subscription"。 |
| `session_path()` / `session_id()` / `session_name()` / `set_session_name(Option<&str>)` / `session_dir()` / `agent_dir()` | 活动 session 身份和显示名称；与构建绑定的 session 根和 agent 配置目录。`set_session_name(Some(..))` 持久化归一化后的名称（临时会话仅存内存）并发 `SessionInfoChanged`；`set_session_name(None)` 以同样的路径清除（持久会话落一条空 `session_info` 条目，事件为 `SessionInfoChanged { name: None }`）。 |
| `new_session()` / `attach_session(path)` / `continue_session()` / `reset()` | 开始全新存储、恢复显式文件、恢复该目录最近的 session，或用空的内存 transcript 替换当前 transcript。全部需要 session 存储和空闲 agent（`reset` 还需存储）；用量总量随切换而变。 |
| `transcript()` / `transcript_json()` / `ephemeral_transcript()` | 当前分支的消息（或无存储时的内存历史）。三者都是 `async`；调用 `agent.transcript().await`、`agent.transcript_json().await` 等。 |
| `is_paged_session()` / `paged_window()` / `transcript_cursor()` / `older_transcript_messages(cursor, bytes, entries)` / `next_older_page(cursor)` / `older_transcript_json(...)` | 大附加 session 是否只保留驻留尾部窗口，以及该 `PagedWindow` 的边界；一次一页有界地遍历被跳过的前缀。所有分页读取都是 `async`（`paged_window().await`、`older_transcript_messages(..).await`、……）。 |
| `history_trimmed_messages()` | 该无存储 agent 上临时历史上限已丢弃的消息总数（1024 条消息 / 100 000 估算 token）。对有存储的 agent 始终为 0。每次裁剪还会 emit `SdkEvent::HistoryTrimmed`，带 delta、保留数量以及由哪个上限强制触发——嵌入式应用没有 stderr 读取方，因此该事件是其唯一的丢弃信号。 |
| `session_stats()` / `context_usage()` | 整 session 的 token/成本/消息总量（`SessionStats`；含分页前缀而不扩宽）和当前 `ContextUsage`。两者都是 `async`：`session_stats().await`、`context_usage().await`。分页 session 的前缀在持有 session 存储锁期间同步流式扫描（blocking 文件 IO、未 offload；超长历史请放到 `spawn_blocking`）。 |
| `clear_queue()` / `queued_messages()` / `steering_messages()` / `follow_up_messages()` | 排空或窥视已排队的 steering/follow-up 消息；`clear_queue` 返回 `ClearedQueue`。 |
| `steering_mode()` / `set_steering_mode(mode)` / `follow_up_mode()` / `set_follow_up_mode(mode)` | steering 和 follow-up 的排队投递顺序模式（`SteeringMode` / `FollowUpMode`）。 |
| `commands()` / `dispatch_command(name, args)` | 列出原生插件 slash 命令并派发一个（回退到 JS 运行时）；返回 `CommandOutcome`。 |
| `set_mode(label)` / `current_mode()` | 通过 `mode` builtin 切换会话模式（`None`/`"normal"` 清除），并从宿主的 status cell 读回当前标签；模式的 prompt、工具围栏与 settle 闸门均来自其 `ModeDefinition`。 |
| `usage_totals()` / `model()` / `thinking_level()` | `UsageSnapshot { turns, total_tokens }`、`ModelRef { provider, id }`，以及生效（已钳制）的 thinking level。 |
| `set_model(model)` / `set_thinking_level(level)` | 为后续运行切换；生效的 thinking level 被钳制到模型支持的范围（`set_model` 之后亦然）。 |
| `set_tool_hooks(hooks)` / `tool_hooks()` | 读取或替换为后续运行安装的按工具 `ToolHooks` 包（`None` 清除）。 |
| `shutdown()` | 中止、最多等待 2 s 让运行 settle、将 agent 标记为已关闭，并运行插件的 `on_shutdown` hooks。后续 prompt 会被拒绝。 |

`AgentOutcome` 携带 `message`（终止性 `AssistantMessage`）、`tool_results`、`messages`（该运行
追加的每条消息，上游 `agent_end.messages`）、`usage`（仅终止消息）、`turns` 和 `aborted`；辅助方法为
`message_text()` 和 `tool_result_texts()`。

`ToolInfo` 是 `{ name, description, parameters: Option<Value> }`。`UsageSnapshot::turns` 统计 loop 轮次——
跨每次 prompt 运行的模型往返，因此一个先调用工具、随后得到最终答案的 prompt 会报告 `2`；它不是
prompt 计数器。

## 错误

每个可失败的 SDK 入口都返回带类型、`#[non_exhaustive]` 的 `SdkError` 接口面：

| 变体 | 含义 |
|---|---|
| `NoModel { message }` | 模型解析失败（无端点，`models.json`/catalog/auth 中也没有）。 |
| `Provider(AiError)` | AI 层拒绝了请求（未知 provider/模型、auth、transport、未终止的流）。 |
| `Io(std::io::Error)` / `Session(String)` | 文件系统或 transport I/O 错误（显示文本是 I/O 错误自身的；其链仍可通过 `source()` 访问）/ session 存储无法打开、创建或持久化条目（运行路径的前置条件拒绝 "already streaming" / "compaction is in progress" 仍为 `Other`）。 |
| `Extension(String)` | 磁盘 extension 加载失败，或构建时 JS 运行时启动失败。 |
| `Aborted` | 运行在产生 assistant 内容之前被中止；后续中止返回带 `aborted: true` 的部分 `AgentOutcome`。 |
| `Unsupported(String)` | 请求的能力未编译进本构建（例如 `tool-*` feature 关闭的 `create_*_tool` 工厂）；消息中指出缺失的 feature。 |
| `Other(String)` | facade 无法归类的任何情况（包括被拒绝的并发 prompt 和插件注册失败）。 |

## 不经过完整 agent 的嵌入

Provider 层是公开的，可单独使用；`AgentBuilder` 只是把它接入 loop。你可以直接驱动
provider：

```rust
use std::sync::Arc;
use futures_util::StreamExt;
use pir::ai::provider::ProviderRegistry;
use pir::ai::types::{Context, Model, StreamOptions};

async fn run_once(registry: &ProviderRegistry, model: Model, context: Arc<Context>) {
    // `stream_unchecked` skips auth resolution; `stream` resolves auth and
    // `complete` also drains to the final message.
    let mut stream = registry.stream_unchecked(model, context, StreamOptions::default());
    while let Some(event) = stream.next().await { let _ = event; }
}
```

- `ProviderRegistry::{stream, stream_unchecked, complete}` 接受 `impl Into<Arc<Context>>`；传入 `Arc<Context>` 可
  避免复制 transcript。`complete` 返回 `AiResult<Arc<AssistantMessage>>`；`stream_unchecked` 跳过 auth
  解析。
- `Provider::stream_shared(model, Arc<Context>, options)` 是共享 transcript 的边界：默认
  实现一次性物化拥有型 context（持有最后一个句柄时为零拷贝），且每个捆绑的
  wire adapter 都覆盖它，直接读取共享 context。
- `pir::agent::agent_loop::ProviderRequest.context` 是 `Arc<Context>`；`context_into_owned` 是恒等
  函数。
- 完整的 session facade 是公开的（`pir::agent_session::AgentSession::new(AgentSessionConfig)`），但 SDK 才是
  受支持的嵌入接口面。

### Durable 内核

`pir::durable` 是默认开启的 `durable` cargo feature（`full` 的一部分）背后的核心 durable
对话/任务/文档运行时；它不会通过 `pir::sdk` 重新导出。`pir task` CLI 使用引擎侧的
`TaskHost` adapter，而嵌入方可直接组合 `Harness`。Rust 快速开始（`JsonlStorage` + `Session`、fork、重新打开和断行恢复）
以及两个不可互换的 `define_task` 函数、task 阶段 sleep/commit 模型和宿主定时器包装器，
见 [`durable-spec.md`](durable-spec.md)——该
页面是规范性参考，此处不再赘述。

`pir task` 宿主支持追加 prompts、自定义 skills/prompt templates、合并 registry 的工具选择，
以及 extensions/MCP。JS durable `Harness`/`createRegistry`/`watchEvents`、普通 `pir -p` 自动创建 durable
tasks、full chord、Cloudflare DO、`database`/`node` facade、IndexedDB/FileSystem 接缝，以及 JS shim
re-pin 仍然推迟。

## 扩展 agent

每条 extension 路径都落到同一个插件宿主：闭包/带类型工具、内联 `AgentPlugin`、编译进二进制的 builtin，
以及 JS extension 共享一个 registry 和一次有序事件派发。

```rust
use std::sync::Arc;
use pir::plugins::{AgentPlugin, PluginInfo, RegistrationContext};
use pir::sdk::AgentBuilder;

struct MyPlugin { info: PluginInfo }

impl AgentPlugin for MyPlugin {
    fn info(&self) -> &PluginInfo { &self.info }
    fn register(&self, ctx: &mut RegistrationContext<'_>) -> anyhow::Result<()> {
        // ctx.register_tool(...), ctx.register_command(...), ...
        Ok(())
    }
}

let builder = AgentBuilder::new()
    .with_plugin(Arc::new(MyPlugin { info: PluginInfo::inline("my-plugin") }));
```

Builtins 通过与 CLI 的 `-e builtin:<name>` 路径相同的 registry 解析。无法附加的名称
会使 `build()` 失败——绝不会是静默空操作：

```text
Unknown built-in extension: builtin:<name>
Built-in extension `builtin:context-mode` is not compiled into this build (the `context-mode` feature is off)
```

agent 目录的 settings 门控也同样适用：`disabledBuiltinExtensions` 会使 `build()`
失败并给出指明该设置的诊断，因此无法通过按名称附加 builtin 来绕过 settings。
`.builtin("builtin:subagent")` 和 `.builtin("subagent")` 等价。

`mode` builtin 添加 `/mode`、`/foreman` 和 `/approvals` 命令（从不添加工具）。其 foreman settings 和
durable journal 通过公共 `pir::foreman` 桥暴露给二进制：
`write_running_sidecar`、`read_status` 和 `decide_approval`。`subagent` 工具的 JSON schema 接受可选的
`isolation`（`none`/`worktree`）、`worktreeMerge`（`auto`/`none`）和 `executor`（`inline`/`process`）字段；
缺失字段保持现有的进程内行为。进程 worker 从当前 `pir`
可执行文件启动（测试中由 `PIR_FOREMAN_PIR` 覆盖），通过
`--append-system-prompt` 接收 agent 正文，并以 `--mode json --no-session` 运行。

### 原生 providers

`ProviderService::register_provider_impl(ProviderBox)` 安装一个由调用插件
绑定所拥有的带类型 Rust provider；从 `AgentPlugin::on_context` 注册它（`register()` 阶段没有
service context）：

```text
ctx.providers().expect("providers bound").register_provider_impl(Arc::new(my_provider));
```

`ProviderBox` 是 `Arc<dyn Provider>`（`crates/pir-core/src/ai/provider.rs:316`）；访问器 `PluginContext::providers()`
（`crates/pir-core/src/plugins/context.rs:229`），trait 方法 `crates/pir-core/src/plugins/services/mod.rs:1815`，实时实现
`crates/pir-core/src/agent_session/plugin_services.rs:2985`。查找顺序为插件拥有的带类型 > session 动态 > 共享动态
> 静态（`crates/pir-core/src/ai/provider.rs:586-640`）；同 id 的注册会跨绑定堆叠，单个绑定内后注册者胜出，且
unregister/`Drop` 只移除该绑定的条目。

JSON 路径 `register_provider(id, config)` 仅支持 `models` / `baseUrl` / `api` / `headers` / `authHeader`
（`apiKey` 提供 header 值）；`streamSimple` / `refreshModels` / `oauth` 回调会被拒绝并给出
诊断，需要带类型的 provider（`crates/pir-core/src/agent_session/providers.rs:2575-2652`；
`crates/pir-core/src/plugins/services/mod.rs:1779-1800`）。原生 auth hooks 保持进程全局、后注册者胜出，没有 session
维度（活动子进程的 `register_auth_hooks` 可为同一 provider id 遮蔽父进程的：
`crates/pir-core/src/agent_session/plugin_services.rs:2999-3030`；`crates/pir-core/src/plugins/services/mod.rs:887-935`）。

`on_event` 是单事件捷径：每次调用一个闭包插件，按注册顺序堆叠，并接收与完整插件相同的
`serde_json::Value` payload。Rust handler 在 builder 表中观察 `tool_execution_update` 和
session 级事件；`tool_call`/`tool_result` 通过同一个统一宿主派发
（`dispatch_hosted_event`、`crates/pir-core/src/agent/tool_execution.rs:1878`、`:2156`），因此每个面都只观察它们一次。

### 公共值类型

| 类型 | 字段 / 变体 |
|---|---|
| `Endpoint` | `base_url`、`api_key`、`api`（`ApiKind`）、`model_id`、`context_window`、`max_tokens`；`Endpoint::new` 默认 128k / 8192。 |
| `ApiKind` | `OpenAiCompletions`、`AnthropicMessages`、`GoogleGenerativeAi`；`wire_id()` 返回 models.json 的 `api` id。 |
| `SystemPromptFiles` | `system`、`append: Option<PathBuf>`；为派生 prompt 显式指定的 prompt 文件（`.system_prompt_files(..)` / `CreateAgentSessionOptions::system_prompt_files`）。相对路径相对于进程 cwd 解析。 |
| `SessionMode` | `DefaultDir`、`Dir(path)`、`Existing(path)`、`None`。 |
| `ToolInfo` / `UsageSnapshot` / `ModelRef` | `name`、`description`、`parameters`；`turns`、`total_tokens`；`provider`、`id`（`Display` 打印 `provider/id`）。 |
| `AgentOutcome` | `message`、`tool_results`、`messages`、`usage`、`turns`、`aborted`。 |
| `ClearedQueue` | 由 `Agent::clear_queue()` 排空的消息。 |
| `CompactionResult` | 摘要、`tokens_before`、`first_kept_index` / `first_kept_entry_id`、`retained_tail`、summarizer `usage`，以及被摘要的文件列表。 |
| `PagedWindow` | `page_start`、`file_bytes`、`parsed_entries`：分页 session 的驻留尾部窗口。 |
| `CommandOutcome` | `ok` 加命令的显示文本（位于 `error` 中）（原生命令也用它承载成功文本）。 |
| `Notification` | 由 `Agent::take_notifications()` 排空的展示型或可操作型 extension 通知。 |
| `SteeringMode` / `FollowUpMode` | 排队投递顺序模式。 |
| `SessionStats` / `ContextUsage` | 整 session 聚合与当前上下文窗口用量。 |

## 图片生成

图片生成属于 `sdk` feature，不需要代理目录、`models.json` 或 `auth.json`，除非凭据链路确实要读取它们。返回的是**字节**：SDK 不会替你决定写到哪。

```rust
// 一行调用，走内置的 OpenAI 默认；key 由凭据链路解析出来。
let image = pir::sdk::generate("a koi pond at ukiyo-e sunset").await?;
std::fs::write("koi.png", image.bytes())?;
```

| 条目 | 作用 |
|---|---|
| `generate(prompt) -> AiResult<GeneratedImage>` | 一行式入口。模型选择顺序：`PIR_IMAGE_MODEL`（目录中的 `provider/id`），否则第一个凭据可解析的内置默认（先 `openai`，再 `google`），否则返回指明该设哪些变量的认证错误。 |
| `generate_image(&endpoint, prompt)` / `generate_image_with(&endpoint, context)` | 通过显式 `ImageEndpoint` 生成一张；后者额外接收图生图/修补输入上下文。两者在结果含多张时**拒绝**返回，而不是只留第一张。 |
| `generate_many(&endpoint, prompt, n)` -> `AiResult<Vec<GeneratedImage>>` | 提供方返回的每一张图。`n` 优先于 endpoint 自身的计数。 |
| `ImageEndpoint` | 零配置端点：`base_url`、`api`（`ImageApi`）、`model_id`，以及可选的 `api_key` / `provider` / 尺寸 / `n` / 质量 / 背景 / 输出格式 / 反向提示词 / 种子 / 请求头 / 超时。`ImageEndpoint::openai()` 与 `::google()` 是内置预设。`provider` 默认跟随**线上** API，因此 OpenRouter 端点解析的是 `OPENROUTER_API_KEY` 而不是 OpenAI 的。 |
| `GeneratedImage` | `bytes`、`mime_type`、`provider`、`model`；`bytes()` 是借用形式的访问器。 |
| `extension_for_generated_image(mime)` | MIME 类型对应的文件扩展名（`image/jpeg` → `jpg`），调用方写文件时不必硬编码 `.png`。 |
| `default_endpoint()` | `generate` 会选用的端点，但不发请求——供前端展示或预校验选择结果。 |
| `generate_images` / `generate_images_with` / `AssistantImages` | 底层 dispatcher 与它的带内结果（`stop_reason`、`error_message`、`usage`）。失败以数据返回而非 `Err`；被中止的运行由 SDK 入口以 `AiError::Aborted` 呈现，绝不会当成可重试失败。 |

`PIR_IMAGE_MODEL=<provider>/<id>` 选择目录中的模型（命令行侧的同一套解析见 [`cli.md`](cli.md#pir-image)）。目录模型及其 API 见 [`providers.md`](../providers.md#image-generation-apis)（该节目前只有英文版）。

## Session 级与运行时的接口面

`AgentBuilder` 是符合人体工学的单 agent 路径。同一个 SDK 还暴露了原生上游 session 对象和
工厂，供自行管理生命周期的应用使用（全部在 `pir::sdk` 中，无需内部模块）：

| 项 | 作用 |
|---|---|
| `AgentSession` / `AgentSessionConfig` / `SessionEvent` / `SessionEventHandler` | 原生 session 对象（CLI 宿主和 JS extensions 使用的同一个）、其配置，以及其订阅 API。 |
| `create_agent_session(CreateAgentSessionOptions)` | 解析服务（settings、model registry、storage、resource loader）并返回 `CreateAgentSessionResult { session, model, thinking_level, resources, model_fallback_message }`。与 CLI 一致：`resource_loader` 未设置时，工厂会为 `cwd`/`agent_dir` 解析环境 `DefaultResourceLoader` 并安装它发现的 skills/templates，因此一个裸的低层 session **并非**封闭的；传入一个 loader（例如 `DefaultResourceLoader::with_home(..).without_skills()`）以固定资源，或设置 `home` 只固定默认 loader 的 `~`/用户全局 `.agents/skills` 作用域而不改动进程 env。system prompt 发现/`PIR_SYSTEM_PROMPT_FILE` 默认开启（项目文件受 trust 门控）；`discover_system_prompt = Some(false)` 禁用它，`system_prompt_files` 提供显式文件，`system_prompt` 优先。 |
| `create_agent_session_services` / `create_agent_session_from_services` | 当多个 session 共享一个环境时，将解析部分和构建部分拆开。 |
| `create_agent_session_runtime` / `AgentSessionRuntime` | 构建 session 加生命周期包装器：`new_session`、`switch_session`、`reload`（均以空闲 session 为前提）和 `dispose`（extension 运行时拆除）。 |
| `ModelRegistry` / `SettingsManager` / `SessionManager` | 模型查找 + 已配置 auth 过滤、settings 快照，以及 session 存储；`ModelRegistry::from_environment_in` / `SessionManager` 可限定到显式的 agent 目录。 |
| `DefaultResourceLoader` / `ResourceLoader` / `DefaultPackageManager` | Skills 和 prompt-template 发现（包括 `resources_discover`），可通过 `CreateAgentSessionOptions::resource_loader` 或 `AgentBuilder::resource_loader` 附加；已安装 package 的资源路径。 |
| `EventBus<T>` / `create_event_bus` | 原生的带类型发布/订阅总线，独立于 agent session 事件流。 |
| `create_coding_tools`、`create_read_only_tools`、`create_tool`、`create_read_tool`、`create_bash_tool`、`create_edit_tool`、`create_write_tool`、`create_ls_tool`、`create_grep_tool`、`create_find_tool`、`create_powershell_tool`、`has_core_tool` | CLI 注册的精确实例内置工具对象；被编译排除时，每个工厂返回指明缺失 `tool-*` feature 的 `SdkError::Unsupported`。 |

**分支、fork 与 session 切换属于运行时层级。** `Agent`（`AgentBuilder` 的结果）没有
`fork` 方法，也没有公开的 session 句柄，因此它能表达的只是一段线性对话。应用需要
分支时，请使用 `create_agent_session_runtime(CreateAgentSessionOptions { .. })` 构建：
结果同时携带 `created.session`（一个 `Arc<AgentSession>`）和
`runtime`（`AgentSessionRuntime`），后者的 `fork(entry_id, ForkPosition)` 在已存储的条目处分支
（`ForkPosition` 为 `pir::agent_session::ForkPosition`），其
`new_session` / `switch_session` / `reload` / `dispose` 管理 session
生命周期。`fork` 与其他生命周期调用一样以空闲为前提。一段线性对话请使用
`AgentBuilder` 路径；需要分支（例如在既有工单上给出替代回复）、session
移交或 extension 运行时拆除时，请使用 runtime 工厂。从已构建好的 `Agent` 到
runtime 没有公开的桥——请提前决定构造路径。

```rust,no_run
# async fn example() -> Result<(), pir::sdk::SdkError> {
use std::sync::Arc;

use pir::sdk::{create_agent_session, CreateAgentSessionOptions};

let created = create_agent_session(CreateAgentSessionOptions {
    no_session: true,
    ..Default::default()
})
.await?;

// The raw session is driven directly; `AgentEvent` is the loop event type.
let terminal = created
    .session
    .prompt("Summarize the repository.", Arc::new(|_event| {}))
    .await?;
let _ = terminal;
# Ok(())
# }
```

已知缺口：原生工厂不会重复 `Agent::attach_session` 的“恢复现有
session 上记录的模型”步骤——请传入存储并显式设置模型，或使用 `Agent::attach_session`；
JS `withSession` 回调是宿主/JS 桥，因此 Rust 嵌入方需调用 `AgentSessionRuntime::new_session` / `switch_session`，然后
运行自己的设置。`CreateAgentSessionOptions::max_turns` 与
`AgentBuilder::max_turns` 都默认 1000。
上游 `CreateAgentSessionOptions.sessionStartEvent` 刻意未暴露：原生工厂不
分类 session 生命周期原因（其首个 prompt 总是派发 `session_start {reason:"startup"}`）；请使用
`Agent::attach_session` / `new_session`（或 runtime 的 switch/fork），它们会以
`previousSessionFile` 发出 `resume` / `new` / `fork`。

## 代理请求

`ProxyProvider` 通过拥有 provider 凭证的应用服务器路由每个模型请求——这是
上游 `streamProxy` 的 Rust 等价物（`POST {proxy_url}/api/stream`、bearer token、SSE 代理事件以
客户端部分重建方式解码）：

```rust,no_run
use pir::sdk::{AgentBuilder, ProxyEndpoint, ProxyProvider};

# let model: pir::ai::types::Model = unimplemented!();
let provider = ProxyProvider::new(
    ProxyEndpoint::new("https://genai.example.com", "proxy-token"),
    vec![model.clone()],
)?;
let agent = AgentBuilder::new().proxy(provider, model).no_session().build().await?;
```

| 项 | 作用 |
|---|---|
| `ProxyEndpoint { proxy_url, auth_token }` / `stream_url()` | 代理坐标；请求发往 `{proxy_url}/api/stream`。 |
| `ProxyStreamOptions::new(url, token)` / `with_stream_options(..)` / `with_client(..)` | 直接调用 `stream_proxy` 的选项：本地 `StreamOptions`（abort、retries）加可选的 transport 客户端。 |
| `stream_proxy(model, context, options)` | 通过代理流式发送一个请求（上游 `streamProxy`）。 |
| `ProxyProvider::new(endpoint, models)` / `with_client(..)` / `endpoint()` | 一个无 key 的 `Provider`，注册所提供的模型；`AgentBuilder::proxy` 是一步到位的路径。 |
| `PROXY_CONNECTION_CLOSED_MESSAGE` | 服务器在无终止事件的情况下关闭时报告的原文错误文本。 |

## Feature flags

极简嵌入以 `default-features = false, features = ["sdk"]` 构建；按需加上 `"session"`（durable transcripts、
`Agent::attach_session`、分页读取）和 `"skills"`。`pir::sdk` **不**属于裸 core（没有
桩）。core——agent loop、provider 框架、session 类型/配置、prompt/skills 渲染和插件
框架——无需任何 UI/JS/phone 栈即可编译（极简 `cargo tree` 中无
tui/ratatui/crossterm/quickjs/phone）；内置工具是独立的 `tools` 聚合（不带它的 `cli` 二进制没有工具，且
`core_tools(true)` 会使 `build()` 失败），`sdk` 本身不新增任何 package，`full` 是默认值。裸 core 中唯一的
刻意重量级是 `reqwest`（带 native-tls）：它支撑 provider HTTP transport
（`ai::transport`）、每个 OAuth 流程（`ai::auth::http`）、远程 catalog 刷新器以及 core
OpenAI 兼容 adapter——而且 core adapter 刻意在不带 feature 门控的情况下编译，使
`--no-default-features` 极简 profile 保持为可运行的 wire agent。因此 SDK 嵌入即使没有
`provider-*` feature 也会继承 HTTP 栈；记录为 PIR-SDK-029。
`pir` 二进制只需要 `cli`，它并**不**隐含 `tools`。

与 SDK 相关的 features：`sdk`（facade）、`catalog`（由 `sdk` 隐含：内嵌 provider catalog）、`session`、
`skills`、`tools`、`provider-*`、`subagent`、`tool-repair`、
`tool-search`、`todo`、`memory`、`mcp`、`context-mode`、`extensions`、`grep-find`、`image-tools`。`with_registry` 无需任何
`provider-*` 即可工作；`endpoint()` 会使 `build()` 失败并指明缺失的 feature；环境解析的 catalog 模型
首次请求会以指明 feature 的错误结束。

推荐组合：

| 形态 | Features |
|---|---|
| 自定义 `Provider` + 内存 agent（封闭，测试） | `sdk` |
| Durable sessions（`attach_session`、分页） | `sdk,session` |
| 通过 `resource_loader` 使用 Skills / prompt templates | `sdk,session,skills` |
| 显式 HTTP `Endpoint`（OpenAI 兼容） | `sdk,provider-openai` |
| 内置编码工具 | `sdk,tools`（或单个 `tool-*` 叶子） |
| 编译进二进制的 builtins | `sdk,subagent` / `sdk,tool-repair` / `sdk,tool-search` / `sdk,todo` / `sdk,memory` |
| JS extensions / `codemode` | `sdk,extensions`（仅 codemode：`sdk,codemode`） |
| 与 CLI 对等的完整接口面 | `full`（嵌入很少需要） |

`codemode` 默认在 worker 进程中运行每个脚本（`pir` 二进制的隐藏入口
`__codemode-worker`）。如果嵌入方自己的二进制没有实现该入口，应设置
`PIR_CODEMODE_WORKER=off` 直接使用进程内沙箱；否则第一次运行会花最多 10 秒
的握手超时探测它，之后在本进程内回退。

没有独立的 `sqlite` feature（node:sqlite/better-sqlite3 宿主 shims 依附于 `extensions`）。`tui`、
`env`、`server`、`cli` 和 `mcp-sd` 是嵌入不需要的宿主 features；[`docs/architecture.md#features`](architecture.md#features)
有完整的 git feature 矩阵与门控图。

按 feature 的实测成本——release 二进制增量与 `cargo tree` 新增的 packages——按层级记录在下方的
[Feature 层级体积](#feature-层级体积可在树内复现) 一节；按 feature 的 `sdk` 矩阵（session、tools、memory、
extensions、mcp、context-mode、image-tools）由外部消费者 crate 测量，该 crate 保留在
`.play/lanes/lane-sdk-dev/apps/quickstart-copy/`（gitignore 的工作材料，不属于发行
package；因新鲜克隆中不存在 `.play/` 而未链接）。

## 打包与体积

crates.io package 是 `pir-sdk`；库以 `pir` 导入，二进制为 `pir`。根 package 携带
其白名单的 `src/**`、`examples/**`、`benches/**`、`schemas/*.json`、说明文字和许可证文件；引擎资源
由单独打包的 `pir-core` crate 拥有（见 `Cargo.toml` includes），其他每个 `docs/**` 页面
都被排除。`cargo package --list --no-verify` 可查看确切的 `.crate` 文件列表。

实测 Windows x64 可执行文件，单个消费者（含 Rust std + tokio + serde_json），fat LTO，一个 CGU，符号
已剥离：

| 嵌入 | opt-level 3 | opt-level `"s"` |
|---|---:|---:|
| 仅 `sdk`，无自定义工具 | 12.11 MiB | **8.67 MiB** |
| `sdk,session,skills` + 一个工具 | 12.63 MiB | **9.15 MiB** |
| 上述 + `provider-openai` + `Endpoint` | 13.99 MiB | **10.11 MiB** |

自定义工具成本约 6.5 KiB。`opt-level = "s"` 是推荐的嵌入默认值：约小 28%，无可测量的
启动成本，且 loop 受 provider I/O 约束。数字包含消费者的 std/tokio。这些行是
一项记录在案的测量（打包轮的 `logs/lane-sdk-package/REPORT.md` 已不在树中）；幸存的
外部消费者固定值是 PIR-SDK-029 和
`.play/evidence/lane-sdk-dev/round27-debug-budget/REPORT.md`（release quickstart 35,094,016 B；support-bot
45,366,784 B）。**不能与 GNU 的按 feature 矩阵直接比较**（仅 sdk 约 38 MB，带 fat 表），而本表是 Windows x64、fat LTO、
一个 CGU、符号已剥离——相同 features，不同产物。可直接复制的 profile：

```toml
[profile.release]
opt-level = "s"
lto = "fat"
codegen-units = 1
strip = "symbols"
```

### Feature 层级体积（可在树内复现）

`scripts/size_matrix.sh` 在树内 `release-size` profile 中构建相同的 `examples/quickstart` 消费者和
零 feature 的 `pir-minimal` 二进制，并
打印下表。行与上方的 feature 阶梯相同，因此
回归会表现为造成它的那一档出现 MiB 跳变。该 profile 是
`opt-level = 3` + thin LTO + `strip`，即**并非**上表中的 `opt-level = "s"` 数字；
层级间的增量才是该脚本的用途。

| 产物 | Features | 字节 | MiB | 依赖 |
|---|---|---:|---:|---:|
| `pir-minimal` | （无） | 18,625,536 | 17.76 | 149 |
| `quickstart` | `sdk` | 19,949,568 | 19.03 | 149 |
| `quickstart` | `sdk,session,skills` | 20,559,360 | 19.61 | 150 |
| `quickstart` | `sdk,session,skills,provider-openai` | 22,369,792 | 21.33 | 160 |
| `quickstart` | `sdk,session,skills,provider-openai,tools` | 24,688,128 | 23.54 | 163 |
| `pir`（完整 CLI + TUI + extensions + 所有 builtins） | `default` | 97,080,320 | 92.58 | 436 |

测量日期 2026-12-10；`pir` 那一行是更早的 `default` 构建结果，该轮没有重测。
`依赖` 是正规依赖闭包里的去重包数（`cargo tree -e normal`），不是链接后的代码量：
一行可以包含某个包，却把它的代码全部剥掉。

从 `pir-minimal` 到 `sdk` 的增量是 1.26 MiB，其中大部分来自内嵌的
provider catalog（`catalog`：43 个 JSON 资源，`CATALOG_FILES` 背后 859 KB 的 `include_str!`）。
`sdk` 隐含它，因为 facade 在叠加 `models.json` 之前先从内置 catalog 解析模型。
在代码中构建自己的 `Model` 且从不调用内置 registry 的嵌入——即
`pir::minimal` 和 `pir-minimal` 的做法——会关闭它并少发布 0.83 MiB；
但此后它拥有整个模型列表，对内置 provider id 的请求会解析为未知 provider，而非解析内嵌文件。

TUI 的图像栈是可分离的，因此纯文本前端可以在不丢失其他任何东西的情况下丢弃它（在精简的
`cli,tools,provider-openai,tui` profile 上测量）：

| 精简 TUI 构建 | 字节 | MiB |
|---|---:|---:|
| `cli,tools,provider-openai,tui,image-protocol`（默认；预览 + 粘贴） | 45,319,168 | 43.22 |
| 关闭 `image-protocol` 的同一构建 | 44,167,680 | 42.12 |

`image`（编解码 crate）依附于 `image-protocol`，`arboard` 的
`image-data` 同样如此，因此关闭该 feature 会移除这组编解码器，而非让它们仍链接给
不再编译的代码。关闭构建失去什么：`terminal.showImages` 渲染 `[Image: …]`，且粘贴的图像
若原本不是 PNG 会被丢弃（PNG 粘贴和文本剪贴板仍可用）。
发行的 `pir` 保持该 feature 开启，因此其体积不变。

2026-12-04 在 `x86_64-pc-windows-gnu` 上测量。`sdk` 相较
`--no-default-features` 多花 5.6 KiB：facade 只是重导出，引擎是同一
棵树。`session,skills` 是尾部页读取器（`memmap2`）加发现；
`provider-openai` 增加 Responses/Codex/`pi-messages` adapters（10 个 packages）；
`tools` 是七个核心工具。`extensions` 是巨大的台阶，且刻意不在此阶梯中：没有嵌入方
应在未主动选择时拉入它（其成本记录在外部 GNU 按 feature 矩阵中——不同产物，因此两者不能直接比较）。

保持 feature 集最小（`full` 是 CLI 对等，不是嵌入）；匹配现有 profile 时，对 `pir` 代码本身而言 `lto`/`codegen-units`
比 `opt-level` 更重要。

> **注（构建时）：**上表是记录在案的 fat-LTO 测量。工作区自身的 `[profile.release]`
> 现在使用 `lto = "thin"` + `codegen-units = 4`，因为 fat LTO 会把整个图串行化到单个 LLVM 模块中，
> 主导了每次 release 构建。在意最后几个百分点体积的嵌入方可在自己的
> `[profile.release]` 中保留 `fat`/`1`——这两个设置对每个消费者独立。

## 验证

```bash
cargo check --examples --no-default-features --features "sdk,sdk-testkit"   # the offline SDK examples
cargo check --no-default-features --features sdk --test sdk_consumer_embed
cargo check --no-default-features --features sdk --test sdk_consumer_surface
cargo check --all-targets --all-features
```

`tests/sdk_consumer_embed.rs` 是 provider/registry/session 契约测试；`tests/sdk_consumer_surface.rs` 固定
了文档化的 builder/agent 方法和 event/error 变体；`tests/sdk_extensibility.rs` 覆盖工具选择、
`on_event`、流过滤和模型/thinking 切换；`tests/suites/sdk.rs` 覆盖 builder 解析、事件
排序、工具、插件、session 和错误映射。`scripts/run_examples.sh` 运行离线示例集。
