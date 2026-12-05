# Codemode

`codemode` builtin 为模型提供一个沙箱化的 QuickJS 脚本，该脚本只能调用其他工具（对应上游
`extensions/codemode`）。

## 激活

注册 `codemode` 工具（与其他所有 builtin 一样可替换），或使用 `--tools +codemode`。每次调用都会执行一个
QuickJS 脚本，其中只有一个 bridge：`await executeTool(name, params)` 与嵌套 tool call 走相同的
hooks/调度器路径（有深度限制）。

## Worker 进程

默认情况下，脚本在 `pir __codemode-worker` 子进程中运行（崩溃隔离；`PIR_CODEMODE_WORKER=0`
则改用线程）。限制项：`PIR_CODEMODE_TIMEOUT_MS`、`PIR_CODEMODE_MAX_OUTPUT_CHARS`、
`PIR_CODEMODE_MAX_OUTPUT_ITEMS`，以及 QuickJS 堆上限 `codemode.sandboxMemoryMb`（默认 128 MiB，
也可用 `PIR_CODEMODE_MEMORY_MB`，`0` = 不设上限），两个沙箱引擎的行为完全一致。

## 脚本接口

嵌套 tool call bridge 属于 tier-1。上游的辅助全局对象（`ALL_TOOLS`、`searchTools()`、`describeTool()`、
`store()`、`load()`）尚未暴露——记录在 MAPPING.md 的偏差列表中。

## 非 LLM 模型

`pi.registerProvider` 也会注册分类器模型和图像模型；它们的请求/响应结构与上游的
`ImageApi`/`ClassifierApi` wire 名称一致（`openrouter-images`、`typesafe-system-one`、`openai-decisions`、
`cloudflare-workers-ai-system-one`）。`models.generateImages`/`models.classify` 可从 extension 中调用。
