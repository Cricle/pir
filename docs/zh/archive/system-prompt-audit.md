# 系统提示：pir vs 上游 pi

系统提示构建器对照上游
`packages/coding-agent/src/core/system-prompt.ts` 的当前状态。未删减的逐行审计
（基线 pir `a07d4d2`，2026-11-04，上游 `38ff99177`）归档于
[`archive/system-prompt-audit-baseline-2026-11-04.md`](../../archive/system-prompt-audit-baseline-2026-11-04.md)。

构建器：`crates/pir-core/src/system_prompt.rs`（`build_system_prompt_sections`、
`render_*_section` 辅助函数）。门面仍暴露历史
`pir::system_prompt` 路径。

## 1. 小节顺序

`build_system_prompt_sections_with_rules` 按以下顺序发出：

1. `preamble` —— 默认文本，或一个覆盖（覆盖会丢弃 2–4）
2. `tools` —— 仅带非空 `promptSnippet` 的工具；为空时为 `(none)`
3. `rules` —— 条件性 shell 规则 + 工具指南 + 固定规则，去除首尾空白
   并去重
4. `docs` —— 仅当解析出的包目录有 `README.md` + `docs/` +
   `examples/` 时
5. `addendum` —— CLI/SDK 追加，以 `\n\n` 连接
6. `project_context` —— AGENTS.md / CLAUDE.md
7. `skills` —— `<available_skills>` XML
8. `cwd`
9. 自定义小节，按插入顺序

这与上游一致。默认 preamble：

```text
You are an expert coding assistant operating inside pir, a coding agent harness.
You help users by reading files, executing commands, editing code, and writing new files.
```

上游为 `… operating inside pi …`。双方都不注入
日期/平台/模型/权限。

## 2. 与上游一致

- XML 包装与小节顺序（preamble 除外）。
- 工具列表渲染：仅 `promptSnippet`，空集为 `(none)`。
- 规则构建、trim、`BTreeSet` 去重、两条固定规则。
- `project_context` 模板与头。
- `addendum` 连接、`<cwd>` 反斜杠 → `/`。
- skills XML 形状、转义、`disableModelInvocation` 过滤、三条
  读取器提示。
- `hiddenTools` 过滤与间接读取器行为。
- `customPrompt` 只替换 preamble/tools/rules/docs。
- Extension `systemPromptOptions` 形状与 `forceSystemPrompt`。
- Context-file 候选顺序、BOM 剥离、worktree shadow。
- Provider 缓存标记（Anthropic/OpenAI）。
- `before_agent_start` 选项变更与重渲染。

## 3. 宿主矩阵

| Host | context files | skills | SYSTEM/APPEND | CLI override | MCP |
|---|---|---|---|---|---|
| TUI | 是 | 是 | 是 | 是 | 是 |
| print | 是 | 是 | 是 | 是 | 是 |
| RPC | 是（session cwd） | 是，遵循 `--skill`/`--no-skills` | 是 | 是 | 是 |
| SDK | 构建时 | 仅当资源非空时安装 loader | 否 —— 需要 `.discover_system_prompt(true)` | `.system_prompt` / `.append_system_prompt` | 是 |
| subagent | 子 cwd | 子 cwd | 否 | 追加 agent 主体 | 子 session |

## 4. 已知偏差

### 有文档记录的产品决策（保留，不要重复上报）

| # | 偏差 | 为何保留 | 回归 |
|---|---|---|---|
| B1 | 除非包目录确实有 `README.md` + `docs/` + `examples/`，否则省略 `<docs>` 小节（PIR-BIN-061 运行时探测；`PI_PACKAGE_DIR` 优先，否则探测可执行文件所在目录） | 上游总是打印其包路径。pir 的契约更强：`<docs>` 从不指名本次安装缺失的路径 —— 发布归档只带 `README.md`，`cargo install` 不带任何资产。 | `prompt_loadout_w22::docs_section_*`、`package_dir_*` |
| B19 | 三条 pir 独有的 `<rules>` 条目 | 每条都编码了上游缺失的一个强制门禁：字面路径校验、`tools.broadSearchGuard`（默认 true）以及完成自检。移除它们会隐藏模型实际会撞上的约束。**`efficient` profile 例外**：它只丢弃建议性的完成自检；两条带门禁的规则在两个 profile 中都保留（`PromptRuleOptions { self_check: false }`）。第四条 bullet（“read it completely, no offset/limit, before overwriting with write”）已被**移除**：上游没有这样的 bullet，而一次实测的 bug 猎取按字面遵守它，把整个 48 KB / 35 KB 文件拉进上下文并导致反复 compaction。它描述的约束在代码中强制（`PIR_READ_BEFORE_EDIT`，默认 `edit-partial`：对从未读取的文件 `write` 被拒绝，部分读取会警告）。 | `prompt_loadout_w22::pir_only_rules_*`、`no_read_before_write_bullet_is_rendered`、`efficient_profile_omits_only_the_advisory_finish_rule` |
| — | 默认工具集是上游四个的超集 | 产品能力，2026-11-14 决定（选项 B：保留装载，修正文档）。权威列表与成本测量：[`FEATURES.md`](superseded/FEATURES.md) §3.1。`efficient` 或 `--tools read,bash,edit,write` 选择上游那四个；`--no-extensions` 留下核心九个；registry 从不会被选择过滤。 | `FEATURES.md` §3.1 |

### 开放偏差

| # | 偏差 | pir 位置 | 上游行为 | 影响 |
|---|---|---|---|---|
| B2 | **已解决**：默认工具顺序现在以上游的核心四个为首 | `crates/pir-core/src/agent/tool_execution.rs`（`active_names_after`）；`definitions`/`print_active_definitions` 从 active 集构建声明的数组 | `DEFAULT_TOOL_NAMES = read, bash, edit, write` | 无 `--tools` 路径过去是普通 `sort()`，因此在 `ctx_*`/`bg_*` 工具被声明后，`read` 位于 23 个中的第 21 位。现在按 `(index in DEFAULT_TOOL_NAMES, name)` 排序，因此前四行与上游一致，其余保持字母序。无论哪种方式，显式 `--tools` 保留自身顺序。由 `declared_tool_array_order_matches_the_tools_section_order` 锁定；顺序线索正是使用 `read` 的原因 —— 见 `docs/system-prompt-audit.md` §4 测量说明 |
| B3 | bash/powershell 片段指向 `PIR_BIN` | `coding_agent/tools/bash.rs`、`powershell.rs` | `Execute bash commands (ls, grep, find, etc.)` | 改变工具选择行为；不可能字节一致 |
| B4 | MCP 小节列出每个启用的 server 加上 `failed: <reason>` | `system_prompt.rs`（`render_mcp_section`） | 仅间接 server、description/instructions，无状态错误 | 冗余行；错误文本可能回显 URL/token 片段 |
| B5 | 与内置名称同名的自定义小节会发出重复标签（`Custom("tools") != Tools`） | `system_prompt.rs`（小节插入 + 自定义循环） | 同名 key 覆盖 | 两个 `<tools>` 块，对模型不可预测 |
| B6 | print 会在 CLI 追加之上再叠加发现的 `APPEND_SYSTEM.md` | `coding_agent/print.rs` | CLI 追加会抑制文件发现 | 双重注入；各宿主不一致 |
| B7 | SDK `.append_system_prompt` 追加到最末尾 | `agent_session/build.rs`、`sdk/builder.rs` | 进入 `addendum`，在 project_context/skills/cwd 之前 | 小节顺序不同；无法结构化消费 |
| B8 | SDK `.system_prompt` 替换整个提示 | `agent_session/build.rs`、`sdk/builder.rs` | `customPrompt` 只替换 preamble/tools/rules/docs | SDK 用户静默丢失 AGENTS.md/skills/cwd |
| B9 | `before_agent_start.selectedTools` 改变提示文本但不改变请求的工具声明 | `agent_session/prompt_loop.rs` | 应用于出站请求 | 提示与请求不一致 |
| B10 | 无 JS 运行时时期望携带空 context/skills | `agent_session/session_ctx.rs` | loader 总是提供 agentsFiles/skills | 原生插件重渲染会丢弃 project_context/skills |
| B11 | `promptSnippet` 被 trim 但未展平为一行 | `system_prompt.rs` | 换行/空白被折叠 | 多行片段破坏列表 |
| B12 | `SystemPromptInput` 没有顶层 `promptGuidelines` | `system_prompt.rs` | 公开的 `BuildSystemPromptOptions.promptGuidelines` | 嵌入者无法表达顶层指南 |
| B13 | 无效小节名会警告并被跳过 | `system_prompt.rs` | 上游抛出 | 配置错误静默失败 |
| B15 | 上下文文件必须是严格 UTF-8；相对 cwd 不会被绝对化 | `coding_agent/files.rs`、`context_files.rs` | Node 替换无效字节；先 `resolvePath(cwd)` | 非 UTF-8 的 AGENTS.md 消失；相对 cwd 错过祖先 |
| B16 | `SystemMessage.sections` 是 `BTreeMap` | `agent_session/messages.rs`、`transcript.rs` | JS 对象插入顺序 | 恢复/导出的转写会重排小节 |
| B17 | `PIR_SYSTEM_PROMPT_FILE` 读取失败会中止 print | `coding_agent/print.rs` | 警告并回退 | 过期路径会杀死无头运行 |
| B18 | `SystemPromptOptions::from_json` 失败会静默回退到默认值 | `system_prompt_options.rs` | 逐字段规范化 | 一个类型错误就丢弃整个 options 对象 |
| M2 | SDK `ResourceLoader` 缺少 prompt/context 访问器 | `sdk/resources.rs` | `getAgentsFiles` / `getSystemPrompt` / `getAppendSystemPrompt` | SDK 无法重新加载提示输入 |
| M3 | `diff_sections` 从未被调用；请求总是发送完整字符串 | `system_prompt.rs`（`diff_sections`） | 增量小节更新 | 死代码 + 无增量路径 |
| M4 | 除 RPC 外的宿主硬编码空 skill 参数 | `coding_agent/context.rs` | 资源驱动发现 | `--skill`/`--no-skills` 在 RPC 之外被忽略 |
| M6 | codemode 不覆盖 `promptSnippet`/`promptGuidelines` | `plugins/codemode.rs` | codemode 提供两者 | 工具在提示中描述不足 |
| M8 | 双方都不注入日期/平台/模型/权限 | — | — | 不是 pir-vs-上游缺口；而是产品问题 |

自基线审计以来已修复：B14（RPC 提示 cwd）、M1（print/RPC/TUI
`SYSTEM.md`/`APPEND_SYSTEM.md`）、M4-RPC（`--skill`/`--no-skills`）以及 M5
（subagent 基础提示）。SDK 仍需显式
`.discover_system_prompt(true)`。

### 测量说明：什么决定了 B2

B2 是这里唯一基于测量证据而非设计偏好而改变的偏差，
因此证据被记录。任务是一次可复现的单一
bug 猎取（`packages/durable/test/harness-inbox.test.ts`，37 个中 6 个失败），通过两个 CLI 以 `--mode json`、同一 provider/model、240 秒
上限、干净的 session 目录，以及一个 bug 即为已提交
状态的 fixture 运行（无 `git diff`、无可达修复提交、无持有
答案的构建产物 —— 在此之前 `git diff`/`git show` 曾直接把补丁交给模型）。

测量证伪的假设：

- *“bash 的片段宣传 ls/grep/find，所以模型从不调用 `read`。”*
  上游 pi 在此任务上的前六次调用**全是** bash（`cat`、`grep`、
  `sed`、`ls`），与 pir 完全一样。片段措辞并不决定这一点。
- *“把 bash 片段收窄到非检查类工作会引导模型使用
  `read`。”* 两次使用收窄片段的运行结果**更差**于
  加宽版本（read 8→3 与 2→1，工具输出 224 KB / 184 KB → 393 KB / 389 KB）。
  已回退。
- *“在 `<tools>` 中列出 12 个 `ctx_*` 工具会让模型使用它们。”* 四种配置下的六次
  运行产生了**零**次 `ctx_*` 调用，无论有无其
  `prompt_snippet`。那些片段仍然保留，只是因为它们不产生可测量的成本，
  且装载无论如何不变。

运行确实显示：

- `read` 与 `bash` 的顺序很重要。上游将 `read` 列第一、`bash`
  第二；pir 的 `sort()` 在
  `ctx_*`/`bg_*` 工具被声明后把 `bash` 放第一、`read` 放在 23 个中的**第 21 位**。每一次曾调用过 `read` 的运行，
  都是 `<tools>` 小节已增长的运行；在纯
  字母序 11 工具小节上的两次运行调用它零次。
- 以核心四个为首是唯一移动第一次工具调用的变更。
  每次运行的前六次调用（最新配置在最后）：
  `base [bash×6]`、`base [bash×9]`、`ctx [bash×5,read,…]`、
  `narrow [bash×6,read,…]`，然后在核心四个在前时
  `order [read,ls,bash,bash,bash,read,…]` 与 `order [bash,read,bash,bash,bash,read,…]`。
  两次顺序运行都在前两次调用内调用 `read`；没有任何更早的
  配置做到过。总数也朝同一方向移动（read 为 13/4，对比
  字母序基线的 0/0，且一次运行中 `bash` 降到 11）。
- 该效应是噪声性的，而非确定性的。上游 pi 自身在同一任务两次运行中
  未做改动，产生了 8 次 `read` 调用与 1 次 —— 而 pir 的顺序
  运行给出 13 与 4。方向一致；幅度不一致。因此本节
  报告计数，而非声称固定改善，B2 也是这里唯一基于此证据改变的偏差。

## 5. 剩余工作

运行时一致性（最高价值）：

1. **Token 估算忽略 `Context.system_prompt` 与 `Context.tools`** ——
   影响 `max_tokens`、compaction 与 `context_usage`。位置：
   `crates/pir-core/src/ai/provider.rs`、`agent_session/compact.rs`、
   `agent_session/stats.rs`。还要重新检查 `CHARS_PER_TOKEN=4.0` 与上游
   3.5。
2. **`before_agent_start.selectedTools` 必须到达装载**（B9）——
   `agent_session/prompt_loop.rs`。

文本与顺序：B2 默认工具顺序、B11 片段展平、B19 相邻的
profile 门控已决定。

宿主行为：B6 print 追加优先级、B7/B8 SDK 提示语义、M4
非 RPC skill 参数、B17 回退。

清理：B5 重复标签、B13 致命的无效名称、B18 `Result` 返回、B16
有序小节、M3 删除或接入 `diff_sections`、B12 添加
`prompt_guidelines`。

## 6. 测试

现有覆盖：`tests/suites/system_prompt.rs`、
`system_prompt_options_units.rs`、`session_context_cli.rs`、
`tests/subagent_builtin.rs`、`tests/suites/sdk.rs`、
`tests/suites/extensions_events.rs`、`tests/suites/print_mode.rs`、
`tool_search_declaration.rs`、`tests/suites/prompt_loadout_w22.rs`。

值得补齐的缺口，按上述偏差列出的顺序：SDK
`SYSTEM.md` 接线、非 RPC `--skill` 处理、`promptSnippet` 规范化、
默认工具顺序、内置片段一致性、重复自定义小节名、MCP
错误脱敏、包含 prompt+tools 的 token 估算、`selectedTools`
装载同步、格式错误的 `SystemPromptOptions`、非 UTF-8 AGENTS.md、相对 cwd
祖先、`PIR_SYSTEM_PROMPT_FILE` 失败容忍、小节插入顺序、
空/重复 AGENTS.md，以及真实宿主中的端到端 `<docs>` 断言。
