# Foreman 模式

`/mode foreman` 运行一个**只读主 session**，通过 `subagent` 把实现委派给 worker，
用独立 reviewer 为每个结果设闸门，并以有界返工循环收尾。三个设置在此默认之上
叠加持久化、审批、隔离和脱离式运行。

实现：`crates/pir-builtin-mode/`（`mode.rs`、`delegation.rs`、
`settings.rs`、`approvals.rs`、`journal.rs`）；脱离式 CLI：
`src/main_cli/foreman_mode.rs`。

## 命令

```text
/mode foreman | normal | plan | auto
/foreman [worktree on|off] [router inline|process] [approvals auto|manual]
/approvals

pir foreman run "<task>" [--foreground] [--worktree] [--router ...] [--approvals ...]
pir foreman status|logs|abort|approve|deny|resume|clean ...
```

默认值：`approvals=auto`、`router=inline`、`worktree=off`。使用这些默认值时，
行为与最初的 foreman 层完全相同。

## 自动 lane 选择

从未输入 `/mode` 的 session 会根据其第一条 prompt 定级并路由：

| 规模 | lane | 保证 |
|---|---|---|
| 小（单一交付物，无序列） | `normal` | `--check` 验证底线 |
| 中（多个交付物，或存在序列） | `normal` | 当常规 session 可用得到 planned-check sidecar 时，使用同一 mode-plugin 底线；`pir task` 直接强制执行其 `CheckSpec`，而不是选择 mode lane |
| 大（众多交付物、长序列或重试） | `foreman` | 独立 reviewer |

定级由 `crates/pir-builtin-mode/src/size.rs` 中的 `size_task` 完成——它是一个
只依赖于 prompt 的纯函数，固定在记录的任务夹具上，而不是模型的自我评估。lane 及其
原因会显示一次并写入 `<session>.lane.json`。

三条规则保证路由不会让任何人意外：

- **选择只发生一次**，在第一条用户 prompt 上。lane 是任务的属性，所以一段
  长对话无法在运行中途翻转保证。
- **用户输入的 `/mode` 永久优先于定级器**。`/mode auto` 把决定权交还回去。
- **大任务绝不会进入需要人工的 lane。** `manual` 审批、
  未激活的 `subagent` 工具，以及一次性 `pir print` 宿主，都会将其降级
  到 `normal` 并给出明确原因：无头运行没有人来做出审批决定或
  回答 reviewer 闸门。`pir print` 报告
  `ExtensionMode::Print`，因此无论 prompt 多大它都留在 `normal`，且 `--check` 底线仍然适用。
  判断依据是该 mode，而非“是否有 UI”：SDK 的 `Headless` 默认**不会**被降级，
  因为嵌入式 session 可以自行对 worker transcript 采取行动。

中途离开已选定的 `foreman` lane 会以记录的原因被拒绝：
该 lane 的保证就是独立 reviewer，在工作被验证之前放弃它，正是路由承诺不会做的事。
逃生口是 `/mode normal --force`，或等待运行结束。

### lane 声明什么

小或中 lane 只声明它可能需要的工具
（`read`、`bash`、`edit`、`write`、`tool_search`，中 lane 再加上 `grep`/`find`/`ls`）。其他所有工具
保持**激活且可调用**——只有声明范围收窄——因此 `tool_search` 仍能触达未被声明的工具，
你自己安装的工具也绝不会被启发式规则隐藏。

这就是为什么 lane 优先于 `--perf-profile efficient`。该 profile 把
*激活*集合收窄到 `read/bash/edit/write`，这会让 foreman session
没有 `subagent`、没有任何可用于委派的东西；现在 mode 会声明其
必需工具并将它们并集回来。显式 `--tools` 仍然优先，且当你的选择
没有留下 `subagent` 时 foreman 会被直接拒绝——无法委派的
foreman 不是更弱的 mode，而是坏掉的 mode。

## 设置

`ModeSettings`（`settings.rs`），按 session 持久化：

| 设置 | 取值 | 默认 | 作用 |
|---|---|---|---|
| `approvals` | `auto` \| `manual` | `auto` | `manual` 会阻塞每次 worker 委派，直到用户做出决定 |
| `router` | `inline` \| `process` | `inline` | `process` 为每个任务运行一个 `pir --mode json --no-session` 子进程 |
| `worktree` | `on` \| `off` | `off` | 每个 worker 在隔离的 git worktree 中运行 |

当前生效的设置会渲染到 system prompt 中的 `<foreman_settings>` 块。
只插入静态文本——用户输入永远不会进入 prompt。

## 工具表面

`MODE_ALLOWED_TOOLS`（`delegation.rs`）——foreman 或 plan session 可以调用的直接工具：

```text
submit_plan, subagent, read, grep, find, ls, tool_search, todo,
bg_status, bg_abort
```

`submit_plan` 仅在 plan mode 中可见。其余一律被阻止，因此主 session
无法自行编辑文件。子进程的工具集更窄：

| 子进程 | 工具 |
|---|---|
| plan-mode subagent | `read`、`grep`、`find`、`ls` |
| reviewer | `read`、`grep`、`find`、`ls`、`bash` |

reviewer 保留 `bash`，因为其契约需要一次冒烟检查，但
失去所有具备写能力的工具。

## 持久化 journal

按 session 的附属文件 `<session>.foreman.jsonl`（`journal.rs`）：仅追加的 JSONL，
超过 256 KiB 或在关闭时重写为一个快照。它会恢复 mode
设置、阶段、worker 代数、reviewer 调用 id、提醒计数、待处理
审批以及 next-worker 审批标志。不依赖 SQLite——JSONL 加
`fsync` 和原子重命名即可满足持久化要求。

调用 id 以稳定的 FNV-1a 哈希存储，而不是原始 id，因此一段长
session 的 journal 保持小巧，并能经受 Rust 升级。

Journal 版本 `1`；审批历史上限为 64 条记录。

## 审批

`approvals.rs`。当 `approvals=manual` 时，worker 委派会被阻塞并给出
稳定原因，同时记录一个待处理请求。决定通过
`/approvals`（TUI）或 `pir foreman approve <id>`（脱离式运行）到达，然后 foreman
恢复运行。

- 批准任务 A 绝不会放行任务 B——每个审批都绑定到其 id。
- 被拒绝的任务可以再次请求；其 id 会作为新请求重新打开，
  而不是被去重掉。
- 被拒绝的调用不会产生 worker 代数。
- Reviewer PASS 按 worker 代数持久化，因此恢复的 session
  不会对已验证的 worker 重复设闸门。
- `/mode normal --force` 是运行繁忙时的紧急出口。

`ApprovalKind` 是 `worker`（默认，以便旧 journal 无需更改即可重放）或
`plan`。plan 审批带有一个 `Verification` 条款：一条或多条必须被执行且成功的
具体 shell 命令。自由文本被刻意设计为不可表示——它无法被检查，
因此模型的声称可能代替证据。

## Worktree 隔离

通过 `worktree on` 或 `subagent` 任务上按调用的 `isolation: "worktree"` 启用。

- 仅为干净的仓库创建 worktree。
- 成功的运行会合并回主工作区；`worktreeMerge` 控制
  如何合并。
- 冲突**或失败的运行**会保留 worktree，以便 foreman 检查
  worker 的部分更改。
- Reviewer 调用针对合并后的工作区运行。FAIL 是正向修复，而非
  自动回滚。

## 进程执行器

`router=process`，或 `subagent` 任务上的 `executor: "process"`，将每个任务
作为 `pir --mode json --no-session` 子进程运行
（`crates/pir-core/src/plugins/subagent/process.rs`）。它解析 JSON 事件
流，并强制执行与 inline 路径相同的轮次/墙钟时间/abort 预算。

- 父进程的 provider 作用域凭据通过
  `PIR_SUBAGENT_API_KEY` 继承——这是一个环境变量，绝非 argv 中的密钥。
- `PIR_SUBAGENT_DEPTH` 跨进程边界携带嵌套深度，使
  全局上限保持有效。
- 并行批次若任一支腿失败就返回错误；损坏的 worker 绝不会
  被报告为成功的批次。

## 脱离式运行

`pir foreman run/status/logs/abort/approve/deny/resume/clean` 复用 `jobs`
supervisor（`pir jobs`）。脱离式运行是一个普通的 `pir --mode json` 进程；
mode 插件会从 `.mode.json` 附属文件恢复 `foreman`，因此不存在单独的
daemon 协议。

手动审批是异步的：第一次运行可能在受阻的委派处收尾，然后 `approve`/`deny`
追加决定并启动新的运行。不存在长期存活的多客户端 daemon，也没有
实时 TUI 附加——`logs --follow` 加 `resume` 涵盖了监控与
续跑。

## Plan 模式

`/mode plan` 保持主 session 只读，并暴露 `submit_plan`。审批后
运行移交给普通执行，计划文本与决定
持久化存储在 journal 中。脱离式 plan 审批会同时把
journal 和附属文件切换到 normal mode。

## 验证底线（`--check`）

普通 `normal` 运行没有正确性保证：工具报错只是一个结果，循环继续。`--check`
增加一条底线——声明的命令真正执行并成功之前，运行不算完成。

```bash
pir -p "修复 duration 解析器" --check "cargo test duration"
pir -c --check "cargo test" --check "cargo clippy -- -D warnings"
```

声明的命令成为本次运行的执行契约：

- **必须真正运行。** 需要一条退出码为 0 的工具结果；说“已验证”或推理正确不算。
- **必须在最后一次修改之后运行。** 验证 → 编辑 → 声称完成会被拒绝；只有之后没有
  任何改动时证据才有效。
- **必须逐字匹配。** 执行的字符串必须等于某个声明字符串（去空白）；
  `cargo test` 不满足 `cargo test --all`。
- **有上限。** 三次提醒后运行可以结束，但会报告 **UNVERIFIED**，而不是已验证。

UNVERIFIED 运行仍会打印模型答案，因此 `pir print` 退出 **3**（不是 0），并向
stderr 打印一行说明闸门。`1` 保持原义：请求本身失败。在能验证之前就失败的运行
报告失败，而不是 `3`。

原则上可以伪造通过——`--check "cat absent.txt"` 在模型创建该文件后会通过。闸门
保留这次通过（真实修复与伪造输入从外部看一样），但提示词禁止为了通过检查而创建
或编辑任何东西；当检查先失败过一次、最终通过前又有工作区写入时，`pir print`
会打印 `VERIFIED WITH WRITES`。

`--check` 随会话持久：在 `-c`/`--resume` 时再次传入会替换存储的列表；不传则保留。
没有 `settings.json` 键。它不门控 `foreman` 或 `plan`：foreman 有自己的独立
reviewer，plan 在审批时安装已批准计划的契约。

## 已知限制

- **审批等待会阻塞该轮。** 审批闸门返回
  `terminate: false`，并请求模型（通过 prompt/notice 文本）结束其
  轮次；决定随后作为后续消息到达。将阻塞设为
  `terminate: true` 曾尝试过并被回退：工具调用终止是批次
  提示，不是 suspend/resume 原语。
- **无头后台完成问题已解决。** 一个在终端模型轮次之后
  完成的后台工具调用过去会被持久化却从不被消费。print 宿主现在会在收尾前执行有界的
  `wait_for_idle`，并在有完成到达时重新投影 session 并再运行一轮
  （`should_replay_background`，上限由
  `AGENT_BEFORE_SETTLE_CONTINUATION_CAP` 控制）。
- **durable 引擎接的是 `pir task`，而不是 foreman。**
  `crates/pir-durable/` 是高保真移植的 `pi-durable`，带有已提交
  状态、可检查点的任务状态机（`Waiting{on}`/`Sleeping{until}`/`Wake`）、
  提交收件箱和后台任务。`full` 二进制通过
  `pir task` 和一个 `pir-core` 的 `PhaseRunner` 宿主暴露它。Foreman 仍使用自己的
  journal、脱离式 worker 进程和审批流；将 foreman 迁移到
  durable 调度器是一次独立的运行编排重新设计，不属于
  任务宿主接线的一部分。
