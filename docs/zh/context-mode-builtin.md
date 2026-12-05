# `context-mode` 内置扩展 —— think-in-code 执行 + FTS5 知识库

`builtin:context-mode` 是 `context-mode` npm 插件的原生 Rust 移植。模型编写
JavaScript（或 TypeScript），在嵌入式 QuickJS 沙箱中运行 —— 与 `pir js` 和 JS 扩展使用相同的引擎和 node
兼容套件 —— 只有 stdout 进入 transcript。原始文件
字节、抓取的页面和索引的段落留在沙箱/SQLite 中，并可通过 `ctx_search` 按主题回忆。

- 纯逻辑：`crates/pir-builtin-context-mode/src/{batch,fetch,chunk,journal}.rs`（请求
  校验、HTTP 规范化、HTML→markdown、文档分块 —— 已发布，不依赖引擎）。
  运行时部分：`crates/pir-core/src/plugins/builtin/context_mode/{mod,exec,index,js,resume}.rs`
  （QuickJS 沙箱、SQLite/FTS5 索引）；`batch.rs`/`fetch.rs` 是 crate 之上的轻量适配器。
  特性 `context-mode`（隐含 `extensions`）；入口 `crates/pir-core/src/plugins/builtin.rs`
  （`name: "context-mode"`、`replaceable: true`、默认启用）。
- 测试：`crates/pir-builtin-context-mode/tests/*.rs`（纯辅助函数）；`tests/suites/`
  中的 context-mode 用例；真实运行评审 `.play/reviews/PIR-BIN-context-mode.md`。

## 1. 工具（12 个）

所有工具都是原生内建扩展；不依赖 npm/@anthropic/cloud。schema 在源码
`parameters()` 实现中精确给出；下表列出面向用户的契约。

| 工具 | 关键参数 | 行为 |
| --- | --- | --- |
| `ctx_execute_tool` | `name`（必填）、`args`（必填）、`background` | 通过常规嵌套调度器调用一个**已注册的可调用**工具，因此该调用继承暴露门控、变更锁、钩子、abort 信号和嵌套深度限制。`ctx_*` 工具会被拒绝（无自递归），且只能在运行中的工具调用内部工作。嵌套调用 id 附加到 `details.nestedToolCallId`。 |

| 工具 | 关键参数 | 行为 |
| --- | --- | --- |
| `ctx_execute` | `code`（必填）、`language`（默认 `javascript`，可选 `typescript`）、`file`（可选，上游形态）、`timeoutMs` / `timeout`（默认 30s，上限 120）、`intent` | 每次调用在持久化运行时上创建一个全新模块；`file` 将一个受限路径暴露为 `process.env.CTX_FILE` / `FILE_PATH`（与 `ctx_execute_file` 相同的限制）；stdout/stderr 各封顶 1 MiB；未捕获异常或非零退出 → 错误栈。若设置了 `intent` 且 stdout > 5 KiB，输出会被索引，只返回匹配的段落标题 + 片段。 |
| `ctx_execute_file` | `path`（必填）、`code`（必填）、`language`、`timeout`、`intent` | 将受限文件暴露为 `process.env.CTX_FILE` / `FILE_PATH`；路径必须解析到 session cwd 内（拒绝 `..`、符号链接逃逸、非文件、>32 MiB）。相同的输出上限/意图行为。 |
| `ctx_batch_execute` | `scripts`（1-16 个，每个含 `code` + 可选 `label`）、`language`、`queries`（≤32）、`source`、`timeoutMs` / `timeout` | 顺序运行 JS 脚本，每个脚本一个事务；每个 stdout 自动索引为 `<source>#<label>`；可选查询在同一往返中返回 top 段落。失败的脚本不会中止批次（`errorPreview`）。 |
| `ctx_batch` | `commands`（1-16 条 shell 命令，必填）、`queries`（1-32，必填）、`timeoutMs` / `timeout` | 上游 shell 批次：命令通过解析后的 shell 在 session cwd 中顺序运行，每个 `$ <command>` 块在一个 `ctx_batch:<hash>` source 下索引，只有匹配 `queries` 的段落返回（回复上限 16 KiB）。失败的命令会被索引且不会停止批次。 |
| `ctx_index` | `content` XOR `path` XOR `url`、`source`、`contentType` | 索引 markdown（按标题切分，保留围栏代码）或文本（约 2 KiB 分块）；`url` 会先抓取并转换页面。每一行都记录写入它的 session 和 worktree（schema v2 scope）。目录：深度 5、200 个文件、每目录 4096 个条目、2048 个目录，跳过 node_modules/.git/dist/build/.next/coverage/.venv/__pycache__，不跟随符号链接，尊重根 .gitignore。 |
| `ctx_search` | `queries` 或 `query`、`scope`（默认 `session`/`worktree`，可选 `project`）、`source`、`contentType`、`limit`（默认 3，限制 1..20）、`offset`、`sort`（`relevance`/`timeline`）、`after` | 在 FTS5 KB 上做 BM25，标题命中权重 5 倍，porter 词干化；去重后的块；`{queries:[{query,results:[...]}]}`。`project` 通过倒数排名融合将 BM25 与新鲜度结合；`timeline` 返回最旧优先并用 `after` epoch-ms 游标翻页（每个命中携带 `indexedAt`）；`offset` 在单个查询内翻页。空 KB → 报错提示先建立索引。 |
| `ctx_resume` | `session`、`seq` | 在压缩后重建本 session 的位置：2,048 字节以内的整条 journal 行（最新/权重最高优先），先错误，然后是索引写入、执行和其他事件。`seq` 返回一条完整的 journal 行（对放不下的行会打印指针形式）。 |
| `ctx_fetch_and_index` | URL + source/content type | 抓取、转换为文本、建立索引；原始页面绝不回显。 |
| `ctx_stats` | 无 | 进程计数器 + 知识库统计，`session`、`project` 和 `allTime` 的 journal 用量行（按 journal 类型分组的调用/字节），以及活动保留上限加上本 session 存储的行/字节（`retention`）。 |
| `ctx_purge` | 需要 `confirm: true`，以及 `source` / `session` / `project: true` 之一 | `source` 删除该 source 的块和抓取缓存；`session` 删除该 session 的 journal 行；`project: true` 清空块、source、抓取缓存和 journal。没有 scope 时整个块存储被删除。存在但不可用的 scope 值会被拒绝，绝不扩大。 |
| `ctx_doctor` | 无 | 只读本地诊断：平台、JS 沙箱状态/启动次数、DB 路径/大小/WAL、FTS5 可用性/schema 版本、块/source 计数、钩子开关/阈值/计数器/最后错误，以及保留上限和本 session 的 `overLimit` 状态。绝不启动 JS 运行时或创建 DB；缺失的 KB 读作零并带 `exists=false`。 |

有意缺席：上游的 `ctx_upgrade`（npm 包更新器）和 `ctx_insight`（厂商
托管分析）没有本地含义；`ctx_doctor` 是本地诊断等价物。
沙箱是嵌入式 QuickJS + node 兼容套件，而非启动 `node`/`python3`：
`javascript` 和 `typescript` 在进程内运行，shell 工作属于 `ctx_batch` 或 `bash`。

## 2. 钩子

`events()` 恰好声明三个，全部默认开启：

- **`session_start`** —— 记录 session id/cwd、绑定 worktree scope，并且（当宿主标记
  一次压缩时）为压缩回忆路径提供种子；绝不打开 DB。
- **`tool_call`**（PreToolUse 路由）—— 阻止 `curl`/`wget`/PowerShell `Invoke-WebRequest`/`iwr`，
  并引导使用 `ctx_fetch_and_index`/`ctx_execute`；阻止对单个非图片且大于 `ROUTING_FILE_THRESHOLD_BYTES`
  （64 KiB）的文件执行简单的 `cat`/`head`/`tail`/`less`
  或 `read`/`read_file`，并引导使用 `ctx_execute_file`。只检查
  无歧义的单文件命令（无管道/重定向/通配符）；`ctx_*` 调用和图片不受影响。阻止
  使用标准的 `{block:true, reason}` 合并，因此模型看到错误，工具永不
  运行。
- **`tool_result`**（PostToolUse 自动索引）—— 大于
  `TOOL_RESULT_INDEX_THRESHOLD_BYTES`（20 KiB）的已定稿文本结果会在 `session:<session id>` 下索引（回退为
  `tool:<name>`），封顶为 `TOOL_RESULT_INDEX_MAX_BYTES`（1 MiB）。同一负载会追加到
  session journal（`tool_result`），以便 `ctx_resume` 能指回它；负载绝不被
  修改。

开关：`PIR_CONTEXT_MODE_ROUTING=0` 禁用阻止；`PIR_CONTEXT_MODE_INDEX_RESULTS=0`
禁用自动索引（也接受 `false`/`off`/`no`）。

## 2a. 按 session 保留（数据库保持有界）

知识库由钩子供给，因此每个限制都**按 session** 强制执行：一个 session
绝不会驱逐另一个 session 的行，且驱逐总是保留最新。上限在
写事务内应用（journal 行、块行、抓取缓存），因此长寿命项目不会让
`.db`/WAL 无界增长，单个巨大结果也不会填满磁盘。

| 材料 | 限制 | 驱逐 |
| --- | --- | --- |
| journal（`events`） | 2,000 行 / session | 最旧的 `seq` 优先 |
| journal 字节 | 32 MiB / session（`bytes` 列求和） | 最旧的 `seq` 优先 |
| journal 年龄 | 7 天 / session | 早于 TTL 的行 |
| 块 | 4,000 行 / session | 最旧的 `(indexed_at, id)` 优先 |
| 块文本 | 64 MiB / session（`LENGTH(title)+LENGTH(content)`） | 最旧的 `(indexed_at, id)` 优先 |
| 抓取缓存 | 项目范围 256 行 / 64 MiB（原始页面不是 session 材料） | 最旧的 `fetched_at` 优先 |

`ctx_doctor` 和 `ctx_stats` 报告活动限制加上本 session 存储的行/字节以及一个
`overLimit` 标志（由旧版本写入的 session 在下一次写入将其修剪之前会读到超限）。手动 `ctx_purge` 语义
不变；自动修剪只丢弃超出上限的材料。

## 3. 默认计划 / 惰性 / 错误

- 默认计划：启用。用 `disabledBuiltinExtensions: ["context-mode"]` 禁用；没有该
  特性时，`ctx_*` 工具缺席，`builtin:context-mode` 报告未知/未编译
  错误。
- 构造插件只分配工具对象和共享状态：不启动 JS 运行时线程，也不
  打开 SQLite。运行时在首次执行时启动；DB 在首次 index/search/resume/
  stats/purge/fetch 时打开。`on_shutdown` 停止运行时并关闭 DB。
- 错误是类型化的工具错误（`isError: true`）：缺失/空的 `code`、不支持的 `language`、
  缺失 `path`、无效的 `ctx_index` `content`/`path`/`url` 组合、路径超出 cwd、
  不支持的文件扩展名、空 KB 搜索、无 `confirm` 的 purge、没有
  `commands` 或 `queries` 的 `ctx_batch`、无 session 或 `seq` 未知的 `ctx_resume`、JavaScript
  栈、超时。失败的批次命令或脚本会被报告（并索引），而不会中止
  同级项。

## 4. 与上游的有意偏差

上面的工具面是上游 v2 的超集（上游没有 `ctx_execute_file`、
`ctx_batch_execute` 或 `ctx_fetch_and_index`；那些作为显式旧版别名保留）。其他
差异是有意为之且用户可见的：

- **PostToolUse 仅索引。** 超过 `TOOL_RESULT_INDEX_THRESHOLD_BYTES`（20 KiB，上游
  在 4 KiB 时触发）的结果会被索引并写入 journal，但模型看到的负载不会被替换为
  选定的块。本移植总是返回工具的真实输出；模型用 `ctx_search` 取回索引
  副本。任何内容都不会被静默丢弃。
- **`ctx_execute` 只运行 JavaScript/TypeScript。** 沙箱是嵌入式 QuickJS + node
  兼容套件；没有嵌入式 Python（已刻意移除），shell 工作属于
  `ctx_batch` 或 `bash` 工具。因此上游的 `python`/`powershell` 执行语言在这里
  返回不支持的语言错误。
- **`ctx_search` 以 `ctx_index` 声明的 JSON `{queries:[{query,results}]}` 形状回复**，
  而不是上游的纯文本命中行。它还额外接受 `limit` 和 `query`
  简写；scope/offset/sort/after 语义一致。
- **`ctx_purge` 在上游的 `source`/`session`/`project: true` scope 之上保留 `confirm: true` 门控**；
  省略所有 scope 仍表示“整个块存储”（旧版
  行为），而非上游的无 scope 错误。
- **`session_start` 上没有自动 resume 提示。** 压缩后模型自己调用 `ctx_resume`
  （或宿主可以展示该块）；本插件绝不从钩子向
  transcript 注入消息。
- **钩子错误会被记录，绝不致命。** 路由/索引失败落入 doctor 计数器和
  最后错误字段，呼应上游的“钩子总是以 0 退出”策略。
