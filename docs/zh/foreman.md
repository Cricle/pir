# Foreman 模式

`/mode foreman` 运行一个**只读主 session**，通过 `subagent` 把实现委派给 worker，
用独立 reviewer 为每个结果设闸门，并以有界返工循环收尾。三个设置在此默认之上
叠加持久化、审批、隔离和脱离式运行。

裁决是**提交的证据**，而不是解析出来的 reviewer 文字：模型调用 `submit_evidence` 工具
提交 `verdict`（`pass`/`fail`）与 `summary`，只有当 judge agent 最近一次 `subagent`
调用也成功时，门才接受 `pass`。foreman 通过 `EvidenceSpec::foreman()`（工具
`submit_evidence`、judge `reviewer`）选用这套机制；它并不专属于 foreman —— 任何用
`ModeDefinition::evidence(EvidenceSpec { tool, judge_agent })` 注册的模式，都会在
自己的工具与 judge 名下获得同样的 worker 世代、三次提醒预算、journal 重放和交付报告。
要定义自己的这类模式，用 `evidence_with_procedure(spec)`，共享流程就会按你的 judge 与
工具来写；见[定义自己的证据模式](builtins.md#定义自己的证据模式)和可运行的
`examples/evidence_mode.rs`。

实现：`crates/pir-builtin-mode/`（纯域：`mode.rs` 的 `ModeId` label、`Phase`，
`delegation.rs`、`settings.rs`、`approvals.rs`、`journal.rs`、`plan_file.rs`、
`panel.rs`）、`crates/pir-core/src/plugins/builtin/mode/` 里的模式*宿主*，
以及本模式自己的插件 `crates/pir-core/src/plugins/builtin/foreman.rs`；
脱离式 CLI：`src/main_cli/foreman_mode.rs`。

`foreman` 与 `plan` 是两个内置能力，不是一个内置能力里的两个分支。
`builtin:mode` 持有唯一的那份状态（当前模式、审批队列、journal、执行契约、
状态栏单元格、band 与面板）；`builtin:foreman` 与 `builtin:plan` 各自通过
`crates/pir-core/src/plugins/mode_registry.rs` 注册一条 `ModeDefinition` ——
label、只读白名单、prompt 段、初始 phase。引擎通过该注册表解析 label，因此
第三方原生插件无需改引擎就能定义模式；`tests/mode_registry.rs` 用一个只由测试
插件定义的 `audit` 模式完整跑通来证明这一点。

## Foreman 专属界面

Foreman 是一套不同的运行制度——worktree 隔离、reviewer 闸门、会阻塞运行的审批
队列——所以交互式 TUI 给它一块专属界面，而不是在共享状态行上留三个缩写：

- **状态带**。foreman 或 plan 模式激活时，编辑器下方常驻一行：
  `Foreman · delegating · 2 checks (flag) · review pending · /approvals ·
  ctrl+shift+m`。它说的是 dock 的语言（`Todos · 1/2 completed · ctrl+shift+t`、
  `Agents · 2 running · ctrl+shift+a`）：模式名、它此刻在做什么、以及此刻真正
  要紧的细节。它刻意不重复 `MODE:`/`PHASE:`——那两个在下一行的页脚单元格里
  ——并且写 `/approvals` 而不是计数，因为页脚的 `APPROVALS:` 已经带了数字。
  设置项只在非默认时出现（`worktree=on`、`router=process`、`approvals=manual`），
  所以默认会话这一行只有模式、活动与快捷键。按优先级构建，窄终端先丢细节，
  但模式与快捷键最后才丢。normal 会话不增加任何行。
- **面板**。`ctrl+shift+m`、`/foreman panel`，或交互会话中不带参数的 `/foreman`
  打开整屏视图，按「用户为什么打开它」排序：先是 `Action needed:` /
  `No action needed` 提示条；然后是 `Now:` 一句话加上 lane、worker 代数与
  checks；接着是 `Workers:` 段，每个活着的 worker 一行（`◐ worker · task ·
  running · 12.3s · 3 turns · 4.2k tok · 最近一行输出`，失败显示 `error: …`）；
  然后 `Usage:` 一行拆分主会话与 worker 的 token、缓存命中率、轮次、成本与
  上下文百分比；`Last delivery:` 一行指向 `/foreman report`；然后是模式保留的
  `Plan`；然后是审批队列（每条待决审批的 id 与摘要）；`Settings` 放在最后，
  因为配置是参考信息而不是活动。`Esc` 关闭。无 UI 的宿主会被告知改用
  `/foreman status`，它以文本打印同样状态。
- **实时 worker 与用量**。subagent 活动板通过 `subagents_progress` 总线通道
  发布运行中的任务；mode 宿主把这些行变成状态带的 `workers 1 running · 1 done`
  与 `84k tok` 段，以及面板的 `Workers:`/`Usage:` 行。主会话自己的花费只在
  模式（或已批准计划的契约）接管会话时从每条 assistant `message_end` 记账，
  普通 normal 会话不为此付出任何开销。
- **在面板里做决定**。由 UI 打开时面板是可交互的：`j`/`k` 或 `↑`/`↓` 移动标记，
  `a` 批准，`d` 拒绝，`r` 带反馈拒绝。`r` 同时适用于 worker 委派与计划：编辑器
  标题会写明类型（`Deny worker <id> with feedback`），foreman 收到同样的
  `FOREMAN APPROVAL DENIED` 跟进消息并附带 `User feedback:` 段，从而换一种
  做法而不是重试。`/approvals` 也提供同样的 `Deny worker #<id> with feedback…` 行。
- **交付报告**。foreman 运行以 `Verified` 或 `Unverified` 结束时，mode 会按
  （worker 代数, 判定）只发一份报告并保留给 `/foreman report`（同时写入
  journal，resume 后仍在且不会重复发同一代数的报告）。报告列出 worker 写/改过的文件（来自 `write`/`edit`/`apply_patch`
  工具调用）、reviewer 的判定与证据（`Verification: reviewer PASS — "…"
  (visual: …)`）、声明检查的结果、worktree 分支去向（`merged, worktree cleaned`
  / `kept at …` / `merge failed: …`）、委派（worker + reviewer）与主会话用量拆分、
  总量与缓存命中率及成本，以及 `Next:` 下一步。`UNVERIFIED` 报告用 `Reason:`（worker 失败、
  reviewer FAIL 证据或闸门耗尽）与 `Verification: not verified` 替换标题行。
  闸门消息本身（`foreman_gate`、`verification_gate`、`foreman_report`）注册了
  原生 message renderer，任何把这类消息作为 custom message 展示的宿主会看到
  带标题的折行卡片，而不是 `[customType]` 加 JSON dump。实时 TUI 里第一次
  reviewer 闸门提示会以折行的 warning notice（`FOREMAN GATE: …`）进入 transcript；
  后续提示和边界草稿留在 session 文件里。

两个界面每次重绘都读取实时状态，阶段变化、新 worker 行或新入队的审批无需重新打开。
待决数量只有一个家——页脚的 `APPROVALS:` 单元格——所以编辑器上方不会再长出第二个
徽标行。

## 命令

```text
/mode foreman | normal | plan | auto
/foreman [panel|status|report|clean]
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

每条模式定义自带白名单（`delegation.rs`）；由定义决定，引擎不匹配 label：

```text
foreman:  subagent, read, grep, find, ls, tool_search, todo, bg_status, bg_abort
plan:     submit_plan, subagent, read, grep, find, ls, tool_search, todo,
          bg_status, bg_abort
```

`submit_plan` 只在 plan 的列表里 —— 这就是为什么 normal 与 foreman 会隐藏它，
也是为什么没加载 `builtin:plan` 的构建既没有该模式也没有该工具。
活动列表之外一律被阻止，因此主 session 无法自行编辑文件。子进程的工具集更窄：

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
daemon 协议。这组子命令随 `foreman` builtin 一起编译，而不是只随
`subagent`：`run` 以及 `approve`/`deny` 启动的后续运行都需要模式定义——
没有它的构建干脆不提供 `pir foreman`，而不是提供一个子进程会退回 normal
模式的命令。

手动审批是异步的：第一次运行可能在受阻的委派处收尾，然后 `approve`/`deny`
追加决定并启动新的运行。不存在长期存活的多客户端 daemon，也没有
实时 TUI 附加——`logs --follow` 加 `resume` 涵盖了监控与
续跑。

## Plan 模式

`/mode plan` 保持主 session 只读，并暴露 `submit_plan`。审批后
运行移交给普通执行，计划文本与决定
持久化存储在 journal 中。脱离式 plan 审批会同时把
journal 和附属文件切换到 normal mode。

Plan 模式就是 `builtin:plan` —— 一个注册了 `ModeDefinition` 与
`submit_plan` 工具的插件；审批由模式宿主持有。它取代第三方 `pi-plan` 包
（`zx06/pi-packages`），`NATIVE_PRECEDENCE` 会在原生 plugin 启用时丢弃已安装的
`pi-plan`，两个 `/plan` 命令不会并存。**不识别** `pi-plan` 的 `[DONE:n]`
步骤标记：计划的步骤是下面这个 `tasks` 数组。

### 计划存档

提交的计划写在会话记录旁的 `<session>.plan.json`（随其他侧车一起被剪枝）：

```json
{
  "version": 1,
  "plan": "1. 拆分插件\n2. 给 plan 一个面板",
  "verification": ["cargo test", "cargo clippy"],
  "tasks": [
    { "id": 1, "subject": "拆分插件", "status": "done" },
    { "id": 2, "subject": "给 plan 一个面板", "status": "pending" }
  ],
  "revisedAtMs": 1760000000000,
  "approval": "plan-3"
}
```

- 读取时校验 `version`：更新版本的文件直接被拒绝，不做猜测。
- `tasks` 是 `submit_plan` 的必填项（每步一个 `subject`，有序）。它同时进入
  执行契约，所以已批准计划的清单能延续到普通执行与 resume。
- `approval` 是决定队列识别该计划的 id。
- 早于 `tasks` 的旧计划仍可读取：该字段是 `#[serde(default)]`，缺失即空计划，
  不是损坏文件。

整个文件在每一帧面板重读，所以 `/plan panel` 与 band 显示的是 session 真实持有的
计划。`/plan status` 打印它，`/plan clear` 撤回未决定的计划；已决定的计划活在
执行契约里。

界面：

- **立即审批。** 新的计划提交（该审批 id 首次创建时）会在插件总线上发出
  `plan_panel_open`，`builtin:plan` 随即自行打开待审批面板——不需要快捷键或命令。
  宿主没有 UI 或没有 transcript 时跳过；同一审批 id 在面板显示期间不会重复打开。
  提交闸门的阻断理由精简为“Plan approval pending (<id>); decide it in the plan
  panel or with /approvals”并保留停止等待指令，transcript 把这次被阻断的调用渲染成
  琥珀色 `· blocked` 等待审批卡片，而不是红色失败。
- **状态带**在 plan 模式激活时加上 `3/7 steps`，而 `awaiting approval` 只在确实
  有决定在排队时出现：侧车里的 `approval` 是提交时写下的 id，所以状态带与面板都
  从 journal 的待决记录判断“还在等”，而不是读那个 id。checks 段读作
  `2 checks (plan)` —— 计划的验收命令就是 checks，所以是一个段而不是对同一批命令
  的两个计数。它指向 `ctrl+shift+n`（计划面板），不是 foreman 的那个。与 foreman
  共用同一行单一发布者，两个模式不会抢 footer。
- **面板**（`ctrl+shift+n`、`/plan panel`）是计划自己的整屏视图：
  `Plan · 1/2 steps · awaiting approval`，用户决定之后变成 `· approved <id>`
  或 `· denied <id>`——侧车只记录了提交时的 id，所以两个界面都从 journal 读裁决。
  单独一行的侧车路径、带 `✓`/`○` 的清单、以及验收命令。`Esc` 关闭，每帧重读文件，
  所以决定不需要重开面板就能看到。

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

验证底线的所有者是 `mode` builtin，因此该 builtin 必须在扩展计划里：如果一次运行
排除了 `builtin:mode`（`--no-extensions`、`disabledBuiltinExtensions: ["mode"]`，
或某个扩展替换了 `mode` 命令），启动时就会报错并提示用 `-e builtin:mode`，而不是
带着被静默丢弃的检查继续运行。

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
