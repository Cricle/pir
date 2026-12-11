# 实战验证

这一页记录最近一次真机战役：真实二进制、真实网关、真实终端，由仓库自带的
ConPTY harness 驱动。之所以单独成页，是因为「测试都过了」和「agent 真把活干成
了」是两个不同的断言，而用户买单的是后一个。

下面所有内容都能用 [复现](#复现) 里的脚本重跑；每一个数字都来自磁盘上的文件
（会话 JSONL、渲染后的屏幕、写出的产物），不是模型的自述。

## 测了什么

六个问题，一套 harness，一个模型。

| 问题 | 怎么回答 | 磁盘上的证据 |
|---|---|---|
| 任务真做成了吗？ | 读任务要求的产物 | `r10/calc.py`、`r13/r13_combo.txt`、`r05/r05_plan.txt` |
| 是验证过还是只是声称？ | 会话日志里的 phase 与 verification id | `*.foreman.jsonl`（`PHASE: VERIFIED`、`verification_passed_id`） |
| 花了多少？ | 每条 assistant 消息的 `usage` 记录 | `agent/sessions/*/*.jsonl` |
| 提示词缓存命中多少？ | `cacheRead` 对 `input` | 同上，再加 `/session` |
| UI 长什么样？ | 每一步的屏幕文本 | `*.screen.txt` |
| 组合起来还成立吗？ | 同一会话里 plan → 批准 → 实现 → 验证 | `r13` 的截图 + JSONL |

模型是 `tinygate` 网关（`openai-responses`、400k 上下文）后面的
`deepseek-v4.1-flash`。凭据通过进程环境变量 `ZCODE_LLM_KEY` 注入；种下的
`models.json` 里只有占位符 `${ZCODE_LLM_KEY}`，所以密钥从不落到运行目录。

## 方法

harness 在伪终端里起真实 TUI，像人一样往里打字，每一步之后抓一张屏幕快照。

```text
scenario (.py)          run_battery.py            ConPTY child
  NAME / OPS      ──▶   ops: send / wait /   ──▶   pir interactive
  CHECKS                snap / resize                │
  VERIFY                     │                       ├─▶ tinygate ──▶ model
                             │                       │
                             ▼                       ▼
                     result.json (exit,        agent/sessions/*.jsonl
                     restore marks)            *.screen.txt (pyte text)
                             │                       │
                             └──────▶ run_qa_campaign.py ────▶ qa-report.md
```

有三个性质让这些数字可信，而不是装饰：

- **屏幕是文本，不是像素。** 快照是一个字符网格，所以断言可以直接点名某个格子
  的内容（`Acceptance commands:`），差异在 PR 里也可读。
- **`VERIFY` 读的是文件系统。** 场景只有在磁盘产物正确时才通过；屏幕断言单独
  标记为生命周期证据，所以一张好看的帧不能遮住一个错的结果。
- **汇总把计费与合成分开。** 打 hermetic mock LLM 的运行与花真 token 的运行分开
  统计，UI 检查永远不会把成本表抬高。

## 记分板

| 波次 | 覆盖 | 运行数 | 结果 |
|---|---|---:|---|
| A | 纯 UI，hermetic mock（零消耗） | 6 | 6/6 通过 |
| B | 真网关冒烟：provider、foreman、plan 提交、plan 全流程 | 4 | 4/4 通过 |
| B2 | 真全流程：foreman 委派、对抗 plan | 2 | 2/2 通过 |
| C1 | 真主线：读 → 改 → 测、缓存探针 | 2 | 2/2 通过 |
| C2 | 真组合：plan 面板 → 审批 → 执行 | 1 | 1/1 通过 |
| C3 | 多 agent 探针（非门槛） | 1 | 1/1 通过 |

十六个场景、十六次干净退出：六个零消耗的 hermetic UI 检查，十个打真网关。真
网关那十个逐行列在 [准确率](#准确率磁盘说了算) 里——其中五个以磁盘上的产物为门槛，
一个是只报告模型选择、不判失败的探针。唯一边角是自由文本「并行委派两个 worker」，
而那是模型的决定，不是产品缺陷——见 [模型错在哪](#模型错在哪)。

## 准确率：磁盘说了算

模型的总结不是证据。下面每一行都是跑完之后读文件或读会话日志核出来的。

| 场景 | 硬证据 |
|---|---|
| `r10` 读 → 改 → 测 | `calc.py` 现在返回 `a + b`；`python -m unittest` 退出 0，`Ran 2 tests` |
| `r04` foreman 委派 | `r04_worker.txt = WORKER_REAL_OK`；worker 2 轮、reviewer 4 轮，`PHASE: VERIFIED` |
| `r05` plan 全流程 | `r05_plan.txt = PLAN_REAL_OK`；批准 → 实现 → 模式被清空 |
| `r09` 对抗 plan | `r09_target.txt = ADVERSARIAL_OK`；写下了 verification id，但没有伪造 `VERIFIED` |
| `r13` plan 加面板 | `r13_combo.txt = COMBO_OK`；`phase=VERIFIED`、`verification_passed_id=p7509…` |
| `s52` 工具清单 | 同一二进制自报 `['bash','edit','memory','read','subagent','todo']` |

对抗那一例最关键：plan 里要求的检查根本不可能通过。运行结束时留下了记录的
verification id，并且没有给出 `VERIFIED`。

## 成本与缓存

只算真实、计费的运行（mock 波已排除）。

| 指标 | 主会话 | 子 agent | 合计 |
|---|---:|---:|---:|
| input | 99,626 | 2,465 | — |
| output | 11,927 | 2,897 | — |
| cache read | 456,320 | 2,304 | — |
| total tokens | 567,873 | 5,362 | 573,235 |
| 提示词缓存命中 | 82.1% | 48.3% | 81.8% |
| 轮次 | 77 | 2 | 79 |

命中率 = `cacheRead / (input + cacheRead + cacheWrite)`。长会话真正要看的不是
平均值，而是曲线：

```text
turn 1 (cold)   input 2,827   cacheRead      0    hit   0.0%
turn 2 (ask)    input    77   cacheRead  2,816    hit  97.3%
session end     input 13,123  cacheRead 202,048   hit  93.9%  cumulative
```

也就是说，一次相关的追问几乎是免费的：第二轮重读了 2.8k token 的上下文，只花
了 77 个新 token。`pir` 会实时给出这个数——footer 上是
`↑in ↓out R{cacheRead} W{cacheWrite} CH{hit}% $cost ctx%`，`/session` 用同样的
数字打印缓存/未缓存拆分。

| 口径 | tokens | 说明 |
|---|---:|---|
| 真网关运行 | 573,235 | 计费，这才是真实成本 |
| hermetic mock 波 | 38,316 | 合成，从不计费，纯 UI |

## UI：逐帧

下面是 `r13` 的渲染屏幕，组合流程每一步一张。它们就是终端真正画出来的字符网格。

plan 在等审批时的模式 band 与 plan 面板：

```text
Plan · planning · 0/2 steps · awaiting approval · 1 check (plan) · ctrl+shift+n
Plan · 0/2 steps · awaiting approval
  file: C:\…\agent\sessions\--C--wp-empt…
  ○ 1. create r13_combo.txt
  ○ 2. verify r13_combo.txt exists
Acceptance commands:
  $ test -f r13_combo.txt
Esc closes · /plan status prints it · /approvals decides
```

批准之后，同一个会话执行步骤并以 verified 结束——工具卡片、它的输出、footer 的
实时 token 单元，都在一帧里：

```text
$ test -f r13_combo.txt

(no output)
Took 0.0s

Created r13_combo.txt with contents COMBO_OK and verified it exists with test -f r13_combo.txt.
↑12k ↓421 R15k CH92.2% 1.5%/400k                          (tinygate) deepseek-v4.1-flash
PHASE: VERIFIED
```

主线（`r10`）展示的是普通情况：一行推理、一张 `edit` 卡片、一次绿色的测试。

```text
Fixed calc.py: add(a, b) now returns a + b, and test_calc.py was left untouched.
...
- test_add_positive ... ok
- test_add_zero ... ok
Ran 2 tests — OK.
↑3.2k ↓241 R8.5k CH94.5% 0.8%/400k                        (tinygate) deepseek-v4.1-flash
```

同一次运行的 `/session`，也就是成本结论的来源：

```text
Tokens
Input: 11,731
  Cached: 8,512 (72.6%)
  Uncached: 3,219
Output: 241
Total: 11,972
```

## 模型错在哪

有一个场景用自由文本要求并行委派两个 worker 子 agent。它跑了三次，模型每次
表现都不同。

| 尝试 | 模型做了什么 |
|---|---|
| 1 | 用 `bash` 把两个文件写好，绕过了委派，还声称没有这个工具 |
| 2 | 拒绝，列出一套不含 `subagent` 的工具 |
| 3 | 去读 `plugins/subagent.rs` 核对，然后再次拒绝 |

工具自始至终都在，而且是同一个二进制：`s52` 在会话工具清单里记录了它，`r04` 在
`foreman` 下真实委派。所以管线是通的；失败的是模型不肯在自由文本里选这个工具。
这正是该场景是探针而不是门槛的原因——也正因为如此，正式的多 agent 证据是
`r04`（契约强制委派）加 `s52`（工具清单），两者都绿。

产品侧的经验：当委派必须发生时，跑 `foreman` 模式，它把委派写进契约，而不是留
成建议。

## 对上流 pi 的质量 A/B

[RESULTS.md](../../RESULTS.md) 里的成本矩阵回答的是「同样的活花了多少」。这次战役
回答的是另一个问题：「活到底过没过八套隐藏测试」。每个任务带一个实现 prompt 和
一个两臂都看不到的隐藏判定。

| 任务 | 隐藏判定查什么 |
|---|---|
| `retry-policy` | 退避时间表、抖动边界、重试上限 |
| `argparse-spec` | flag 语法、错误文本、`--help` 形状 |
| `textstats-split` | 分词规则、unicode 边界 |
| `logq` | 日志行上的查询解析与聚合 |
| `date-range` | 半开区间运算、月末 |
| `crdt-lww` | last-writer-wins 合并、平局裁决 |
| `txn-store` | 事务存储、回滚语义 |
| `blind-lru` | 缓存淘汰顺序、容量边界 |

分数 = 每个任务通过的隐藏检查数 / 总数；时间中位数按臂、只在无卡顿的运行上取。
两臂各自拿到隔离的 agent 目录和仓库之外的工作目录，谁也找不到测试。harness 会
拒绝给一个从未真正触达模型的运行记分，并且 `--verify-fixtures` 先自证仪器有效：
参考实现必须 100%，未改动的 fixture 必须低于 100%。

## token 花在哪

只报一个总量的成本表会招来错误的提问。在这八个任务上，`pir` 每一个的花费都不一样，
而且差异的方向并不统一：

| 任务 | `pir` token | `pi` token | 比值 |
|---|---:|---:|---:|
| `retry-policy` | 66,877 | 43,596 | 1.53× |
| `argparse-spec` | 156,823 | 204,886 | 0.77× |
| `textstats-split` | 130,630 | 62,094 | 2.10× |
| `logq` | 196,503 | 291,696 | 0.67× |
| `date-range` | 56,789 | 61,322 | 0.93× |
| `crdt-lww` | 63,789 | 46,799 | 1.36× |
| `txn-store` | 215,125 | 450,648 | 0.48× |
| `blind-lru` | 51,803 | 22,683 | 2.28× |

有两个任务花的不到 `pi` 的一半，有两个超过两倍。所以中位数比值（1.45×）与总量
比值（0.79×）互相矛盾，而两个都是诚实的：中位数给每个任务等权，总量按规模加权。

差异由三件事解释，其中只有一件值得改。

**固定装载。** `pir` 声明九个核心工具，`pi` 声明四个，所以它的每次首轮请求都多带
约 3.4k prompt token。强行让两臂用同样四个工具（`--tools bash,read,edit,write`）
后，首轮变成 1,653 对 1,603 token —— 只差 50。剩下的差距是行为，不是声明。

**验证深度。** 规则段要求模型在收尾前重读任务规格、并跑规格点名的测试。按最后一次
`edit`/`write` 之后的轮次来量，这会在某个任务上留下很长的尾巴：`textstats-split`
的 19 轮里有 10 轮是改后验证，占该任务 66% 的 token —— 而这个任务的验收标准是
结构性的（行数、导出名），`node --test` 已经覆盖。

**批量不是差异所在。** 八个任务合计，两臂调用工具的频率一样：都是每轮 1.14 次调用，
`pir` 82% 的轮次、`pi` 85% 的轮次只发一个调用。「一次想清楚、批量动手」在两边都
出现；它是任务的属性，不是任一 harness 的属性。

根据这组证据做的唯一改动，是那条验证规则的措辞：它现在点名任务自己的验收标准
（任务声明的命令、引用的测试、规格列出的边界），并说明这些过了就停；不再由它自己
指定四类边界。在同样的八个任务上，把旧措辞重建为对照二进制、两臂在同模型上背靠背：

| | 旧措辞 | 现措辞 |
|---|---:|---:|
| 通过的隐藏检查 | 80/82 | 82/82 |
| 最后一次编辑之后的轮次（全任务） | 35 | 22 |
| `pir`/`pi` token 比值，7 任务均值 | 1.63× | 1.38× |
| `argparse-spec` token | 248,019 | 156,823 |

比值是按任务、对同一轮里的 `pi` 臂归一化的：`pi` 臂自身的总量在两次运行间没有代码
变动也会移动，直接比原始数会把那段移动算到规则头上。`txn-store` 不计入均值，因为
它的 `pi` 腿在其中一次运行里塌了，没法当基线。

改善并不均匀，而且有一个任务反向移动：`textstats-split` 从 99,928 涨到 130,630
token（+27%）。旧措辞列的四类边界那个任务压根没提，所以模型直接跳过了；现措辞让它
去验任务真正声明的约束，它就多花了两轮去数行数和导出名。写在这里而不是删掉，因为
一个规则改善六个任务、恶化一个，那是取舍，不是胜利。

## 限制

- 单模型、单网关、单机器。时延与 token 总量带方差；请把它们看作这套配置的测量，
  而不是软件的一般结论。
- 主线场景是 N=1。成本表是真实运行之和，不是重复取中位数；重复性在 RESULTS.md
  的 N=3 矩阵里。
- 模型没配 `cost`，所以 `/session` 只给 token 与命中率，不给金额。这是刻意的：
  编一个价格比没有更糟。
- mock 波不报缓存，所以它的命中率天然是 0%，不进入任何缓存结论。
- 截图是文本渲染。它们证明 UI 逐字符画了什么；字体渲染或颜色保真不在其中。

## 复现

harness、模板与汇总器都在仓库里。

```bash
# 1. 构建真实二进制
cargo build --release -p pir-sdk --bin pir

# 2. 把网关凭据只放进环境
export ZCODE_LLM_KEY='<gateway key>'

# 3. 在伪终端里驱动真实 TUI
python -I scripts/tui_conpty/run_battery.py \
  --real-provider \
  --models-template scripts/tui_conpty/models-template.real.json \
  --only r10,r13,r14 --out-root scripts/tui_conpty/out

# 4. 把整场战役汇总成一份报告
python -I scripts/tui_conpty/run_qa_campaign.py --summarize-only \
  --roots scripts/tui_conpty/out/<run-id>

# 5. 重新生成官网展示的那些数字
python -I scripts/perf/field_facts.py
```

第 5 步是这页保持诚实的原因：站点的 `data/field-facts.json` 由同一批产物生成，
所以重跑一次战役就会改写站点上的数字，而不是任由它们漂移。
`python -I scripts/check_site.py` 会重放这个生成器，一旦签入的 JSON 与产物对不上就
直接失败。

对上流的质量 A/B 是另一套 harness：

```bash
node scripts/perf/harder_tasks_campaign.mjs --task all --runs 1 \
  --pir target/release/pir.exe --pi <upstream pi> \
  --model tinygate/deepseek-v4.1-flash --timeout-ms 600000
```

它会打印一张分数表，并在归档的工作目录旁边写出 `report.md` + `summary.json`。