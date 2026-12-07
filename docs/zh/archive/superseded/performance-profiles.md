# 性能 profile

`pir` 有一个可选的性能 profile。默认是 **balanced**，它保持历史工具装载、无限制的 tool-result 文本、compaction 阈值与 turn 限制不变。

> **balanced 默认工具装载是上游 pi 的一个有文档记录的严格超集。**
> 在没有 `--tools` / `settings.defaultTools` 时，完整构建会声明注册期生效的核心九个加上默认激活的内置工具（即 [`FEATURES.md`](FEATURES.md) §3.1 中列出的 15 个；先前的 `python` 内置已被移除，因此移除前的“24 tools / ~+33 KB / ~+8.3k tokens”数字比当前构建多一个工具），而上游 pi 的隐式集是四个（`read`、`bash`、`edit`、`write`）。多出的五个核心工具是 pir 的能力（进程内 grep/find、`ls`、调度器拥有的后台控制），而内置工具是默认开启的扩展层；记录到的成本是首个请求上约 +33 KB 的 `tools[]` JSON（约 +8.3k tokens）。[`FEATURES.md`](FEATURES.md) §3.1 是权威列表、理由与测量。`efficient`（见下）与 `--tools read,bash,edit,write` 都选择上游那四个；`--no-extensions` 留下核心九个；无论哪种方式都不会让工具变得不可达（registry 从不会被选择过滤）。

## 选择 profile

有三种方式，作用范围依次增大：

| 途径 | 方式 | 是否影响 read/bash 输出上限？ |
|---|---|---|
| 单次调用 | `pir --perf-profile efficient …` | 是 |
| 单进程 | `PIR_PERF_PROFILE=efficient pir …` | 是 |
| 单项目 | settings.json 中的 `"performance": {"profile": "efficient"}` | **否** |

设置文件形式是唯一微妙的情况：它选择 profile 的 turn、token 与 context 预算，但不包括工具输出上限，因为后者由 CLI/watcher 层在设置文件解析之前应用。如果设置文件中的 profile 也必须收紧工具输出，请设置 `PIR_TOOL_OUTPUT_MAX_*`。

```json
{
  "performance": {
    "profile": "efficient"
  }
}
```

## `efficient` 改变了什么

`efficient` 面向对成本/延迟敏感的无人工值守运行与 A/B 测量。它选择以下默认值（每个字段都可覆盖）：

| 设置 | Efficient 默认值 |
|---|---:|
| `toolResultMaxBytes` | 24 KiB |
| `read`/`bash` output cap | 1,000 lines / 24 KiB — 由 `--perf-profile efficient` 或 `PIR_PERF_PROFILE=efficient` 应用；设置文件中的 `performance.profile` 不会触及这些上限（可用 `PIR_TOOL_OUTPUT_MAX_*` 覆盖） |
| `softTurnBudget` | 24 turns |
| `hardTurnBudget` | 48 turns |
| `maxTotalTokens` | 250,000 |
| `subagentMaxTurns` | 100 |
| `subagentMaxTotalTokens` | 100,000 |
| `contextFilesMaxBytes` | 64 KiB |
| bash command timeout | 默认 30s |
| broad-search guard | **在每个 profile 中默认开启**；拒绝 `find /`、对 `/tmp`/home 的递归 grep/rg，以及 `cd /tmp` + 项目搜索/测试 |

## Prompt 规则

该 profile 还会改变四条 pir 独有的 `<rules>` 条目：`efficient` 保留镜像硬门禁的三条（read-before-edit、字面路径、broad-search），只省略建议性的最终自检（“Before finishing, re-read the task specification…”）。那条 bullet 没有对应的 tool/agent 门禁，上游 `buildRules` 也没有等价物。`balanced` 保留全部四条。省略以 prompt 规则选项实现，而非按 fixture 或按工具的特殊例外。

## 先读后编辑（read-before-edit）

read 门禁本身在两个 profile 中都保持生效。`edit-partial`（默认）是中间档：部分读取可以编辑但会警告，而从未读取或已过期的文件仍被拒绝，且 `write` 仍要求一次完整、未变更的读取。

| `PIR_READ_BEFORE_EDIT` | 行为 |
|---|---|
| `off` | 完全不检查 |
| `warn` | 警告后继续 |
| `edit-partial` *(默认)* | 部分读取：编辑时警告；过期/从未读取：拒绝；`write` 严格 |
| `edit-warn` | 部分读取**与**过期读取都警告；`write` 严格 |
| `enforce` | 旧的严格门禁：每次编辑都要求一次完整、新鲜的读取 |

大小写不敏感；`0`/`false`/`disabled` = `off`，`warning` = `warn`，未设置或无法识别的值在两个 profile 中都解析为 `edit-partial`。

## 广泛搜索防护

该防护由 `tools.broadSearchGuard` 控制（默认 `true`）。只有在工作流确实需要全文件系统搜索时才将其设为 `false`：

```json
{"tools":{"broadSearchGuard":false}}
```

## 工具选择

在 `efficient` 模式下，隐式工具选择是核心四个工具（`read`、`bash`、`edit`、`write`），与上游 `pi` 一致。其他所有已注册工具仍可通过显式的 `defaultTools` 或 `--tools` 选择使用；MCP 直接工具保持其注册激活行为。长于 `toolResultMaxBytes` 的 tool result 在到达模型前会用头/尾标记缩短；完整载荷仍保留在 session/UI 数据中。

## 测量任务质量（`scripts/perf/harder_tasks_campaign.mjs`）

五个隐藏测试任务（`retry-policy`、`argparse-spec`、`textstats-split`、`logq`、`date-range`）各自带一个 `fixture/`（模型起点）、一个 `reference/`（完整解）和一个 `hidden/` 判定器。一个任务只有在**两端都真实**时才是可用的测量工具——`reference/` 得 100%，且 `fixture/` 不能得 100%。harness 会在任何模型启动前证明这一点：

```bash
node scripts/perf/harder_tasks_campaign.mjs --verify-fixtures
```

它按任务打印一行（`reference`、`fixture`、是否可用）：全部可用退出 0，否则退出 2。正式 campaign 会先跑同一项检查，失败就中止而不是产出分数；`--skip-fixture-check` 可以绕过，但控制台与写出的 report/summary 都会记录该基准未经验证。

`argparse-spec` 就是这道门禁存在的原因：它的 `reference/` 的行为与被告诉模型"是权威来源"的 `README.md` 在两处不一致——`--no-name=value` 的 `UNEXPECTED_VALUE` 的 `.option`（reference 报正向名 `name`，README 可读成字面 `no-name`），以及 `"abc\`（reference 报 `DANGLING_ESCAPE`，而 README 的"未闭合引号抛 `UNMATCHED_QUOTE`"可读成 `UNMATCHED_QUOTE`）。两个模型家族都选了 README 的字面读法，于是该任务把所有模型静默压到 20/22，而分数看起来像能力差距。现在 README 明确写清这两条规则，并由门禁确认 fixture 起点、reference 与一份"只照文档实现"的版本三者一致（0/22、22/22、22/22）。

另外两点这个 harness 不测量，读表前需要知道：

- **单次运行不是一个分数。** 同一个 release 二进制在 `argparse-spec` 上三次跑出 17、18、20（满分 22；那次 17 是同一个 `.option` 拼写错误一次性挂掉三个测试）。用 `--runs` ≥ 3 并读中位数；两个 CLI 之间的单次差异是噪声。
- **`pi` 可能超过单腿超时**（某次 campaign 里 `pi` 901 s vs pir 203 s），所以某个任务上 `pi` 看起来"一样好"时，可能读到的是被截断的一腿。

## 预算与何时终止 run

软 turn 预算只向当前 run 的其余请求注入一条临时的收敛指令。它从不会加入 session 转写、message 事件或恢复历史。硬 turn 预算与累计 token 预算会以可识别的 `StopReason::Error` 终止未完成的 run，因此被截断的 run 永远不会被报告为成功。

`subagentMaxTurns` / `subagentMaxTotalTokens` 界定 `subagent` 工具启动的每个子 run（单个、链式、并行、内联与进程执行器）。它们不替代逐 run 预算：子方在两者中较低的限制处停止，subagent 预算停止会报告为 `Subagent token budget
exceeded` / turn 上限错误，而非成功结果。`PIR_SUBAGENT_MAX_TURNS` 与 `PIR_SUBAGENT_MAX_TOTAL_TOKENS` 覆盖设置值；`0` 移除对应的上限。

## 无设置文件时

当不需要设置文件时，使用 CLI 标志或进程内开关：

```bash
pir --perf-profile efficient --mode json --print ...
PIR_PERF_PROFILE=efficient pir --mode json --print ...
```

## 另见

- [`settings.md`](../../settings.md) — `performance` 键与所有预算字段
- [`environment-variables.md`](../../environment-variables.md) — `PIR_PERF_PROFILE`、`PIR_TOOL_OUTPUT_MAX_*`、`PIR_SUBAGENT_MAX_*`、`PIR_READ_BEFORE_EDIT`
- [`FEATURES.md`](FEATURES.md) §3.1 — 权威默认工具列表与该超集的测量成本
