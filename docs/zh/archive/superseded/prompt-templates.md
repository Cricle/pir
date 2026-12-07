# Prompt templates

Prompt templates 是会成为 `/` 命令的 markdown 文件：正文即模板，文件名主干即命令名。它们永远不会加入 system prompt —— 它们是编辑器侧展开（与上游一致）。Skills（见 [skills.md](skills.md)）是对应的 system prompt 侧机制。

## 在哪里发现模板

发现按以下顺序运行；某个名称的第一次定义胜出，并输出一条记录冲突的诊断。

| 优先级 | 来源 | 说明 |
|---|---|---|
| 1 | `--prompt-template <PATH>` | 显式；即使带 `--no-prompt-templates` 也会加载 |
| 2 | 项目 settings 中的 `prompts` 路径 | 受 trust 门控 |
| 3 | `<cwd>/.pi/prompts` | 受 trust 门控 |
| 4 | 用户 settings 中的 `prompts` 路径 | 始终 |
| 5 | `<agentDir>/prompts` | 始终 |
| 6 | 已安装的 packages | 按 package 自身的模式过滤 |

`--no-prompt-templates` 禁用第 2–6 行 —— settings 路径、两个自动目录以及 package 提供的 prompts。显式传入的 `--prompt-template` 路径仍会加载，因为它是显式请求。

相对的 settings 条目会相对于 `<cwd>/.pi`（项目作用域）或 `<agentDir>`（全局作用域）解析。两个自动目录只加载其直接子级 `.md` 文件；settings 条目可以指向文件或目录，package 过滤器则用于选取嵌套的 markdown 文件。

## 文件格式

```markdown
---
description: Review a diff for concurrency hazards
argument-hint: <path or area>
---

Review $1 for concurrency hazards. Compare against the rest of $@.
```

| Front-matter 字段 | 作用 |
|---|---|
| `description` | 显示在 `/` 补全中。默认：正文第一个非空行，截断到 60 个字符 |
| `argument-hint` | 可选，显示在命令旁的提示 |

两个字段都是可选的；没有 front-matter 的文件也是有效模板，其描述为第一行。

## 使用模板

`/review concurrency` 会展开模板，然后把结果作为 prompt 发送。参数以类似 shell 的引号规则拆分：引号只在参数开头开启引用参数，因此单词内的撇号保持字面，而引号包围的空字符串（`""`）会保留为一个参数。

| 替换 | 展开为 |
|---|---|
| `$1`、`$2`、…… | 第 N 个位置参数 |
| `$@`、`$ARGUMENTS` | 全部参数，以空格连接 |
| `${1:-default}` | 参数 1，缺失时用 `default` |
| `${@:-default}`、`${ARGUMENTS:-default}` | 全部参数，或 `default` |
| `${@:N}` | 从位置 N 开始的参数 |
| `${@:N:L}` | 从位置 N 开始的 L 个参数 |

`${@:0}` 按 bash 惯例视为 `${@:1}`。

在活动 session 中新增或修改模板后，请运行 `/reload` —— 发现发生在启动与 reload 时，而非每次按键时。

## 另见

- [`skills.md`](skills.md) — 对应的 system prompt 侧机制
- [`cli.md`](../../cli.md) — `--prompt-template`、`--no-prompt-templates`
- [`packages.md`](packages.md) — 包如何贡献模板
