# `tool-search` 内置扩展 —— BM25 延迟工具发现

`builtin:tool-search` 是上游 `extensions/tool-search/{index,tool}.ts` 的原生 Rust 移植。
它注册面向模型的 `tool_search` 工具：在**尚未激活**的
`codemode` / `deferred` 工具上做 BM25 搜索，并把匹配项载入 session 的活动集。

- 纯逻辑：`crates/pir-builtin-tool-search/src/search.rs`（分词器、BM25 排序器、
  schema 文本遍历器 —— 已发布，不依赖引擎）。运行时部分：`crates/pir-core/src/plugins/builtin/tool_search.rs`
  （该工具、活动集覆盖、可达规则）；特性 `tool-search`；入口
  `crates/pir-core/src/plugins/builtin.rs`（`name: "tool-search"`、`replaceable: true`、默认启用）。
- 上游契约：`toolSearchSchema`（`tool.ts:159-164`）；行为以
  上游扩展源码为准。测试：`crates/pir-builtin-tool-search/tests/search.rs`（排序、顺序、
  脚本处理）加上 `tests/suites/plugins_w11.rs`（`tool_search_next_request`）。

## 1. 工具契约

只有一个工具 `tool_search`：

| 参数 | 类型 | 语义 |
| --- | --- | --- |
| `query` | string，必填 | 搜索查询。会去除首尾空白；为空/仅空白 → `query must not be empty`。 |
| `limit` | number，可选 | 最大匹配数。默认 `8`（`DEFAULT_TOOL_SEARCH_LIMIT`）。必须是有限整数 `> 0`；`0`、负数、小数、字符串和 `null` 的处理：`null` = 默认值，其他无效值 → `limit must be a positive integer`。 |

暴露方式是 `ModelOnly` 且 `default_active: false`，因此该工具存在于 registry 中，但在被选中（MCP 的
`deferred` 可达层会自动激活它）或被 `--tools`/`tool_search` 自身加载之前不会被声明。

成功结果是上游形状的文本加 details：

```json
{
  "content": "Loaded 2 tools. They are available from your next call:\n- name: first description line\n...",
  "details": { "loaded": ["name", "..."] },
  "isError": false
}
```

没有候选或没有 BM25 匹配时返回 `No matching tools found.`，`details.loaded = []`
且 `isError: false`（不是错误）。基础设施错误（无 session 环境、无
活动 registry）返回 `isError: true`。

## 2. 激活与默认计划

- 候选：具有 `Codemode` 或 `Deferred` 暴露方式、不在当前有效
  活动集中、且未被 `--exclude-tools` / `-name` 条目排除的工具。候选顺序
  在排序前按工具名排序，因此 BM25 分数相等时结果是确定的。
- 结果以 `baseline ∪ matches` 写回 `ToolSessionEnv::active_override`，位于
  一个写保护之下（同批次搜索会串行化）。session 从该单元重建其 loadout，
  且 `agent_loop` 在每次 provider 请求前刷新 `context.tools`，因此匹配项可在同一运行的
  下一次请求中调用。
- 两个活动集存储的优先级：原生单元 → JS `setActiveTools` 覆盖 → 宿主
  选择。若 JS 覆盖修剪了运行 registry，则在搜索前会协调到 JS 集合，
  因此原生单元不会遮蔽它。
- 默认计划：启用（`default_enabled: true`）。用
  `disabledBuiltinExtensions: ["tool-search"]` 禁用；在缺少 `tool-search` 特性的构建中，
  该工具缺席，`builtin:tool-search` 报告未知/未编译的内建扩展错误。

## 3. 事件

无。插件不声明 `events()`，也不消费宿主通知；激活是
工具调用内的同步操作。下游的 `tool_call` / `tool_result` 事件对接下来调用的任何工具来说都是普通的
宿主事件，并非由本插件发出。

## 4. 错误路径

| 条件 | 结果 |
| --- | --- |
| 工具背后无 `ToolSessionEnv`（非 session 宿主） | `isError: true`，`tool_search requires a session environment` |
| `query` 缺失/为空 | `isError: true`，`query must not be empty` |
| `limit` 非整数 / `<= 0` | `isError: true`，`limit must be a positive integer` |
| 无活动 registry | `isError: true`，`tool_search found no live tool registry` |
| 无可用候选 / 零匹配 | 成功，`loaded` 为空 |

## 5. 边界 / 偏差

- 在没有 `AgentSession` 的情况下驱动 `agent_loop` 的宿主（print 模式直接构建 `ToolSessionEnv`）
  没有可读的已解析活动集；暴露默认值是唯一的基线。
- 将并集写入原生单元仍会遮蔽之后的 JS `setActiveTools`；这是
  已记录的两存储权衡。上游写入其单一存储。
- 读-改-写并集位于工具中，而非单独的排序器存储；这只是语言移植
  形态差异，行为在可观察契约上与上游 `searchAndLoad` 一致。
