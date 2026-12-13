# 会话、检查点、后台任务与持久任务

pir 把四类长期状态分开管理：**会话记录**、**文件检查点**、**后台任务**、
**持久任务**。它们各有存储位置与恢复规则。

## 会话

会话是 `<agent-dir>/sessions/<encoded-cwd>/` 下的 JSONL 记录，与上游 pi 字节兼容。
`PIR_SESSION_DIR` 覆盖根目录；设置 `sessionDir` 与 `--session-dir` 也参与解析。

```bash
pir                         # 新建交互会话
pir -c                      # 继续最近会话
pir -r                      # 恢复选择器
pir --session <id|path>     # 打开指定会话
pir --session-id <uuid>     # 精确 id
pir --fork <id|path>        # 在当前叶子分叉
pir --no-session            # 临时会话，不落盘
pir --no-context-files      # 跳过 AGENTS.md / CLAUDE.md
```

交互模式加载 `AGENTS.override.md` / `AGENTS.md` / `CLAUDE.md`，支持 `/model`、
`/thinking`、`/compact`、`/sessions`、`/help`，以及扩展注册的命令。会话头记录
cwd、模型与协议版本（8）；版本不匹配会拒绝打开，而不是静默迁移。

会话选择参数在启动时解析一次。`pir task` 需要持久存储，因此拒绝 `--no-session`。

### 保留与清理

```bash
pir sessions prune [--dry-run] [--all] [--json] \
  [--max-age-days D] [--max-sessions N] [--max-bytes B]
```

默认不删除任何东西；显式运行且未配置 `sessionRetention` 时，默认边界是
30 天 / 500 个会话 / 2 GiB。被 `.task-session-path` 引用的持久任务记录会跳过。

## 文件检查点

`edit` 与 `write` 在修改前为目标文件做快照，检查点账本支持查看与恢复：

```bash
pir checkpoint list [--session <path>] [--limit N] [--json]
pir checkpoint restore <id|latest> [--session <path>] --root <dir> \
  [--dry-run] [--json]
```

`--root` 约束所有恢复路径，试运行与真实恢复都必须提供；不会用会话头里的 cwd
作为安全根。`latest` 解析为会话中最新检查点。

## 后台任务

`pir jobs` 运行脱离当前进程的命令，agent 退出后仍存活，并跨进程跟踪
（pir 原生能力；上游 `pi` 没有 `jobs`）：

```bash
pir jobs start -- <command...>   # 脱离运行，打印 job id
pir jobs list                    # 最新在前（--json）
pir jobs status <id>             # 持久状态（--json）
pir jobs wait <id> [--timeout S] # 等待终态（默认 600 秒）
pir jobs log <id> [--lines N]    # 输出尾部（默认 4096 行 / 262144 字节）
pir jobs reap <id>               # 状态 + 输出，标记已收割（--json）
pir jobs kill <id>               # 杀掉 supervisor 进程树
pir jobs clean [--older-than-days D | --all]  # 清理任务目录（默认 7 天）
```

每个任务位于 `<agent-dir>/jobs/<job-id>/`，含 `meta.json` 与上限 256 MiB 的
`output.log`，由脱离的 supervisor 写入。`start` 支持 `--cwd <dir>` 与
`--shell <path>`（必须是支持 `-c` 的 shell），命令必须放在 `--` 之后。
任务的终态取自 **shell 本身**的退出：命令启动的后台进程（例如
`(sleep 3600; …) & exit 0`）不会让任务继续显示 `running`——supervisor 只在
有界静默窗内排空输出（0.5 秒；若输出持续到达最多 5 秒），随后记录退出。

## 持久任务

`pir task` 运行带单一预算的多阶段目标，记录可跨重启恢复。它是长任务的非交互
形式；foreman 与 TUI 分道见 [`foreman.md`](foreman.md)。

```bash
pir task "<目标>" \
  --phase plan="写计划" \
  --phase build="实现" \
  --phase check="运行检查" \
  --budget-turns 40 --budget-tokens 200000 \
  --check "cargo test" \
  --json
```

| 参数 | 含义 |
|---|---|
| `--phase NAME=INSTRUCTION` | 有序阶段（可重复） |
| `--budget-turns N` | 跨阶段总 agent 回合上限 |
| `--budget-tokens N` | 跨阶段总 token 上限（`0` 关闭） |
| `--check <command>` | 任务结算前必须运行的声明检查（可重复） |
| `--task-store <dir>` | 持久存储目录（默认 `<session-dir>/tasks`） |
| `--task-id <id>` | 恢复已有任务 |
| `--retry` | 配合 `--task-id` 清除重启上限并重跑 |
| `--json` | 输出一份机器可读摘要 |

任务记录包含一个目标、有序阶段、一个预算和阶段游标。预算贯穿阶段：恢复的任务
从已扣减的预算继续，而不是重新开始。阶段中崩溃的任务从最后提交点恢复；预算耗尽
的任务带原因停泊，而不是静默成功。`--check` 命令在创建存储前校验并限数，检查
修复回合从同一任务预算扣除。

引擎侧契约（记录、存储、事务、effect sandwich、终态、崩溃循环保护）见
[`durable-spec.md`](durable-spec.md)。

## 另见

- [`cli.md`](cli.md) — 全部参数与退出码。
- [`foreman.md`](foreman.md) — 分道与委派。
- [`durable-spec.md`](durable-spec.md) — 持久化内核。
- [`settings.md`](settings.md) — `sessionRetention`、`sessionDir`。
