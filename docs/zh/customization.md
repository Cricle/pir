# 技能、提示词模板与包

有三类资源无需写扩展就能扩展模型能力：**技能**（系统提示词知识）、
**提示词模板**（`/` 命令）、**包**（两者的可安装集合）。发现顺序是确定的：
同名定义先到先得，冲突会记录诊断。

## 技能

技能是 `SKILL.md` 目录，或根级 `.md` 文件；校验后的元数据注入系统提示词，
正文由 `/skill:<name>` 按需展开。

### 发现顺序

| 优先级 | 来源 | 说明 |
|---|---|---|
| 1 | `--skill <PATH>` | 显式 |
| 2 | 项目设置 `skills` 路径 | 受信任门控 |
| 3 | `<cwd>/.pi/skills` | 受信任门控 |
| 4 | 祖先 `.agents/skills` | 从 cwd 向外走到 git 仓库根；受信任门控 |
| 5 | 用户设置 `skills` 路径 | 不受信任门控 |
| 6 | `<agentDir>/skills` | 不受信任门控 |
| 7 | `~/.agents/skills` | 不受信任门控 |
| 8 | 已安装的包 | 按包自己的模式过滤 |

遍历遵守 `.gitignore`、`.ignore`、`.fdignore`，不进入 `node_modules` 或 `.git`；
符号链接目录会被跟随。

### 格式

```markdown
---
name: release-notes
description: 把变更总结成发布说明
---

给模型的指令，markdown。引用文件相对本目录解析。
```

| 字段 | 必填 | 限制/作用 |
|---|---|---|
| `name` | 是 | ≤ 64 字符 |
| `description` | 是 | ≤ 1,024 字符 |
| `disable-model-invocation` | 否 | 为 true 时不在系统提示词中广告，但 `/skill:<name>` 仍可用 |

校验失败是结构化诊断（缺 name、空 description、超长、front-matter 畸形），技能
会被跳过，不会带残缺契约加载。

`<available_skills>` 以 name + description + path 注入系统提示词，与上游 XML 块
一致。path 是模型打开正文的方式：块本身**不内联**指令。`/skill:<name> [args]`
把正文展开并把参数附后。系统提示词区块与 `/skill` 补全共享同一发现集合。

发现遍历位于 `skills` cargo feature 之后。关闭时入口返回“没找到”并给一次性警告
诊断，而不是返回空列表让人误以为“这里没有技能”。

## 提示词模板

提示词模板是 markdown 文件，正文是模板，文件名 stem 是命令名。它们从不进入系统
提示词——是编辑器侧展开。

### 发现顺序

| 优先级 | 来源 | 说明 |
|---|---|---|
| 1 | `--prompt-template <PATH>` | 显式；即使 `--no-prompt-templates` 也加载 |
| 2 | 项目设置 `prompts` 路径 | 受信任门控 |
| 3 | `<cwd>/.pi/prompts` | 受信任门控 |
| 4 | 用户设置 `prompts` 路径 | 总是 |
| 5 | `<agentDir>/prompts` | 总是 |
| 6 | 已安装的包 | 按包自己的模式过滤 |

`--no-prompt-templates` 关闭第 2–6 行。显式 `--prompt-template` 仍加载，因为它是
明确请求。设置里的相对路径在项目作用域相对 `<cwd>/.pi`，全局作用域相对
`<agentDir>`。两个自动目录只加载直接子 `.md`；设置条目可以指向文件或目录。

### 格式与替换

```markdown
---
description: 审查 diff 的并发风险
argument-hint: <路径或区域>
---

审查 $1 的并发风险，并与 $@ 的其余部分对照。
```

两个 front-matter 字段都可选；没有 front-matter 的文件也是合法模板，描述默认取
正文第一行（截断到 60 字符）。

参数按 shell 风格引用拆分：引号只在参数开头开启引用，所以单词内的撇号保持字面；
带引号的空串（`""`）保留为一个参数。

| 替换 | 展开为 |
|---|---|
| `$1`、`$2`、… | 第 N 个位置参数 |
| `$@`、`$ARGUMENTS` | 全部参数，空格连接 |
| `${1:-default}` | 参数 1，缺省时用 `default` |
| `${@:-default}`、`${ARGUMENTS:-default}` | 全部参数，缺省时用 `default` |
| `${@:N}` | 从第 N 个起的参数 |
| `${@:N:L}` | 从第 N 个起的 L 个参数 |

`${@:0}` 按 bash 约定视为 `${@:1}`。在活动会话中添加或修改模板后运行 `/reload`
——发现发生在启动与 reload，而不是每次按键。

## 包

`pir install <source>` 安装扩展包并记录到设置；每次启动都会消费这些条目。

### 来源

- `npm:<name>[@version]` — 用配置的 `npmCommand` 安装到
  `<agentDir>/npm/node_modules/<name>`（项目作用域：
  `<cwd>/.pi/npm/...`）。
- `git@host:path`、`https://host/path.git` 或 `git:host/path` — 克隆到
  `<agentDir>/git/<host>/<path>`（项目作用域：`<cwd>/.pi/git/...`）。
- 本地目录路径，相对作用域基目录记录。

用户作用域写 `~/.pi/agent/settings.json`；项目作用域写
`<cwd>/.pi/settings.json`（受信任门控）。同一来源的项目条目优先于全局。

```bash
pir install <source> [-l]     # 安装；-l 写项目作用域
pir list                      # 列出已安装来源
pir remove <source> [-l]      # 删除条目与副本
pir update [source]           # 重新克隆/刷新
pir config [--json]           # 查看资源并启用/禁用
```

### 包贡献什么

启动时扫描每个已记录包的安装目录：

1. `package.json` 的 `"pi"` 清单：

   ```json
   {
     "pi": {
       "extensions": ["ext/*.ts"],
       "skills": ["skills/"],
       "prompts": ["prompts/"],
       "themes": ["theme.json"]
     }
   }
   ```

   路径与 glob 相对包根（`*` 每段，`**` 跨段）。

2. 否则使用约定目录：`extensions/`、`skills/`、`prompts/`（递归 `*.md`）、
   `themes/`（递归 `*.json`）。

包贡献的资源排在设置/自动路径之后、内置能力之前；CLI `-e` / `--skill` 仍然优先。
缺失安装会跳过并记日志（运行 `pir install`）。包扩展与其他扩展一样在 QuickJS
下运行，共享同一套由 Rust 实现的 Node 内置模块；超出该表面的模块或入口在调用
时失败并给出警告，不会阻塞启动。

### 虚拟 SDK 模块

导入 pi SDK 的包解析到内置 shim，不需要复制 `node_modules`。完整表面见
[`extensions.md`](extensions.md)；入口包括：

- `@earendil-works/pi-coding-agent`、`pi-agent-core`、`pi-tui`、`pi-ai`。
- `@earendil-works/pi-codemode` — 声明/渲染器；沙箱调用路由到宿主的原生 QuickJS
  沙箱。
- `@earendil-works/pi-env` — protocol-v1 daemon 上的 env 客户端。
- `@earendil-works/pi-durable` — 持久化 SDK 薄表面；不支持的面抛
  `<api> is not supported by the pir extension runtime` 并带 `code`。

## 另见

- [`extensions.md`](extensions.md) — 编写 JS/TS 扩展。
- [`cli.md`](cli.md) — `--skill`、`--prompt-template`、`-e`、`--no-*`。
- [`settings.md`](settings.md) — `skills`、`prompts`、`packages`、
  `enableSkillCommands`。
