# `tool-repair` 内置扩展 —— 助手工具调用修复流水线

`builtin:tool-repair` 是 npm **`pi-tool-repair` 0.3.6**
（monotykamary/pi-tool-repair）的原生 Rust 移植。它**不注册任何工具、命令或 flag**；其工作横跨两个宿主
接缝：

1. **`message_end` 修复** —— 一个专用的原生钩子（`LoopDeps.message_end_repair`，在
   `crates/pir-core/src/agent_session/tool_repair.rs` 和 `crates/pir-core/src/coding_agent/print.rs` 中接线），在已定稿的
   助手消息被持久化和重发之前修改它。
2. **`before_provider_request` schema 清理器** —— 在统一的
   插件事件分派上做 Phase 0 锚点渗漏修复，由模型 id 门控。

- 纯逻辑：`crates/pir-builtin-tool-repair/src/{repair,aliases,config,grammar,types}.rs`
  （已发布，不依赖引擎；消息 DTO 通过宿主适配器无损往返）。
  运行时部分：`crates/pir-core/src/plugins/tool_repair.rs`（插件、`message_end` 钩子、
  Phase 0 处理器和引擎消息垫片）；特性 `tool-repair`；入口
  `crates/pir-core/src/plugins/builtin.rs`（`name: "tool-repair"`、`replaceable: true`、
  默认启用）。
- 上游依据：包 `src/index.ts:111-134`（Phase 0）、`:136-231`（strip 处理）、`:400-434`
  （phantom 规范化）、`:709-963`（live-schema 修复）、`src/grammar-repair.ts`（十个族）、
  `tool-repair.ts:73-105`（请求处理器）、`:109-173`（message_end 顺序）。

## 1. 修复流水线（`message_end`）

由 `repair::repair_message_with_grammar` 按顺序应用：

1. GLM token 泄漏剥离。
2. 锚点渗漏剥离。
3. 语法泄漏恢复/剥离（十个族；按族和模型门控恢复或剥离）。
4. 针对真实 `AgentTool::parameters()` schema 的 live-schema 修复（重命名别名字段、
   强制转换数字字符串、丢弃未知属性）。
5. Phantom `toolUse` 规范化。
6. 已定稿消息写回；修正后的调用就是 session JSONL 存储并在下一轮重发的内容。无法修复的调用保留其原始错误。

当设置了 `PI_TOOL_REPAIR_DEBUG` 时，每次修复会输出一行 stderr 调试日志（上游打印
多行块）。配置从 `PI_TOOL_REPAIR_DEBUG` 和
`<agent-dir>/extensions/pi-tool-repair.json` 惰性加载；文件缺失时应用包默认值。

## 2. `before_provider_request`（Phase 0）

- 恰好消费一个事件：`EventInterest::List(["before_provider_request"])`。
- 门控：从 `AgentPlugin::on_session_context` 缓存的模型 id（或请求的模型）必须
  在 `anchorBleedModels` 中；否则处理器返回 `None`，宿主保留原始 body。
  对于惰性模型，宿主可以完全跳过安装传输钩子（`handler_active_for_event`）。
- 激活时，`sanitize_request_payload` 从序列化的请求
  `payload` 中剥离锚点渗漏文本；清理后的 body 作为合并后的事件结果返回，因此之后的插件和
  观察者也能看到它。
- Print 和 session/AgentSession 宿主都通过同一统一分派路由此事件；
  原生面在 print 模式下同样运行。

没有 `tool_call` / `tool_result` / `session_start` 处理器。`on_session_context` 不是插件
事件；它是宿主快照推送，仅用于缓存模型 id 并惰性设置配置。

## 3. 默认计划 / 特性门控

- 默认计划：启用。用 `disabledBuiltinExtensions: ["tool-repair"]` 禁用。
- 原生优先：当内建扩展和 JS `pi-tool-repair` 包同时出现在
  有效扩展计划中时，`plugins::loader::tool_repair_precedence` 会丢弃 JS 条目，使
  流水线绝不运行两次。内建扩展禁用时，JS 包作为回退面保留。
- 没有 `tool-repair` 特性时内建扩展缺席；`builtin:tool-repair` 报告
  未知/未编译的内建扩展错误，且 JS 回退仍可用。

## 4. 错误路径 / 已知边界

- session 快照中畸形或缺失的模型会清除请求门控（安全：不重写）。
- 不带 `tools`/`response_format` 的请求负载保持不动（`sanitize` 返回
  `false`）。
- 裸字符串的 tool-call 根无法经由消息流水线出现，因为 Rust 将参数解析
  为对象映射；`wrapRootStringAsObject` 已移植，但只能通过逐调用
  API 到达。
- Live-schema 验证使用注入的 preflight 验证器；此处不存在并行的验证器。
- 修复保留原始调用 id；恢复的语法调用会得到
  `tool_repair_<grammar>_<base36>_<i>` id。失败的修复绝不把有效结果变成
  错误；它保留原始消息。
