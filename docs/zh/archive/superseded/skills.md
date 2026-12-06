# Skills

Skills 是 `SKILL.md` 文件夹（或根级 `.md` 文件），其通过校验的元数据会被注入 system prompt，其正文可按需通过 `/skill:<name>` 展开。

## 在哪里发现 skill

发现按以下顺序运行；某个名称的第一次定义胜出，并输出一条记录冲突的诊断。

| 优先级 | 来源 | 说明 |
|---|---|---|
| 1 | `--skill <PATH>` | 显式 |
| 2 | 项目 settings 中的 `skills` 路径 | 受 trust 门控 |
| 3 | `<cwd>/.pi/skills` | 受 trust 门控 |
| 4 | 祖先目录中的 `.agents/skills` | 从 cwd 向外直至所属 git 仓库根目录；受 trust 门控 |
| 5 | 用户 settings 中的 `skills` 路径 | 从不进行 trust 门控 |
| 6 | `<agentDir>/skills` | 从不进行 trust 门控 |
| 7 | `~/.agents/skills` | 从不进行 trust 门控 |
| 8 | 已安装的 packages | 按 package 自身的模式过滤 |

该遍历遵循 `.gitignore`、`.ignore` 与 `.fdignore`，且从不深入 `node_modules` 或 `.git`。符号链接的文件夹会被跟随。

## SKILL.md 格式

```markdown
---
name: release-notes
description: Summarize changes into release notes
---

Instructions for the model, markdown. Referenced files resolve relative to
this folder.
```

| 字段 | 是否必填 | 限制 / 作用 |
|---|---|---|
| `name` | 是 | ≤ 64 个字符 |
| `description` | 是 | ≤ 1,024 个字符 |
| `disable-model-invocation` | 否 | 为 true 时该 skill 不在 system prompt 中公布，但 `/skill:<name>` 仍然可用 |

一个 skill 要么是包含 `SKILL.md` 的目录，要么是根级 `.md` 文件。校验失败会产生结构化诊断（缺少 name、description 为空、超长、front-matter 格式错误），且该 skill 会被跳过 —— 绝不会以不完整的契约加载。

## 如何到达模型

`<available_skills>` 以 name + description + path 的形式注入 system prompt，与上游的 XML 块一致。path 是模型打开正文的途径：该块**不会**内联指令内容。

`/skill:<name> [args]` 会把 skill 正文展开到 prompt 中并附加参数。system prompt 中的对应小节与 `/skill` 自动补全共享同一份已发现集合，因此能自动补全的 skill 就是模型被告知过的 skill。

## 特性门控

数据面 —— skill 类型、front-matter 辅助函数与 prompt 渲染器 —— 始终会被编译，因为 system prompt 与 session 的 `skills` 字段会引用它。发现遍历位于 `skills` cargo feature 之后。

当 `skills` 关闭时，入口点保持其签名并返回“未发现任何内容”外加一条一次性警告诊断，而非返回一个读起来像“这里没有 skill”的空列表。

## 另见

- [`prompt-templates.md`](prompt-templates.md) — 编辑器侧展开，skills 的对应物
- [`cli.md`](../../cli.md) — `--skill`、`--no-skills`
- [`environment-variables.md`](../../environment-variables.md) — skill 路径
