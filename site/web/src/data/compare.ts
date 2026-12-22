/**
 * The upstream comparison and the measured charts.
 *
 * Every claim here is checkable against this repository or against the
 * upstream checkout the port was audited against (pi v1.5.2, commit
 * b4afdddf44). Facts that cannot be sourced are not on this page — that is
 * why there is no "N× faster at coding" headline: the model-token A/B matrix
 * in RESULTS.md came out *in upstream's favour* on several task classes, and
 * quoting it as a win would be a lie. The one multiplier on the landing page
 * is process overhead — session reopen and first-token latency — which is a
 * separate, repeatable measurement and is labelled as such.
 *
 *   - --check absent upstream: packages/coding-agent/src/cli/args.ts
 *   - no foreman / lane / jobs / task subcommand upstream: same file, plus
 *     grep -r foreman packages/ returns nothing
 *   - Node >= 22.19.0: packages/coding-agent/package.json engines
 *   - binary sizes / packages / startup: `scripts/perf/site_facts.py` (measured on
 *     this tree); request payload: the historical 0.3.4 planning notes
 *   - SDK embed sizes: docs/sdk.md §Packaging and size
 *   - 1000-round residency: docs/sdk.md (R56 arms)
 *   - session-listing RSS: CHANGELOG.md 0.0.2
 */

import type { Localized } from './features'

export interface CompareRow {
  /** The dimension, e.g. Runtime. */
  dimension: Localized
  /** What upstream pi does. null means "no such surface". */
  upstream: Localized | null
  /** What pir does. */
  pir: Localized
  /** True when the row is a pir advantage rather than a difference. */
  edge: boolean
}

export const compareRows: CompareRow[] = [
  {
    dimension: { en: 'Runtime', zh: '运行时' },
    upstream: {
      en: 'Node.js ≥ 22.19.0 + npm tree',
      zh: 'Node.js ≥ 22.19.0 加一棵 npm 依赖树',
    },
    pir: {
      en: 'One native binary — no V8 in the process',
      zh: '单个原生二进制，进程里没有 V8',
    },
    edge: true,
  },
  {
    dimension: { en: 'Install', zh: '安装' },
    upstream: {
      en: 'npm install + bin shim',
      zh: 'npm install 加 bin shim',
    },
    pir: {
      en: 'One script or one archive',
      zh: '一条脚本或一个压缩包',
    },
    edge: true,
  },
  {
    dimension: { en: '“Done” means', zh: '「做完了」意味着' },
    upstream: {
      en: 'The model says so',
      zh: '模型说做完了',
    },
    pir: {
      en: '--check exited 0 after the last edit, else 3',
      zh: '--check 在最后一次修改后以 0 退出，否则 3',
    },
    edge: true,
  },
  {
    dimension: { en: 'Effort per task', zh: '任务投入' },
    upstream: {
      en: 'One mode for every prompt',
      zh: '所有 prompt 用同一种模式',
    },
    pir: {
      en: 'Sized by a pure function: normal / plan / foreman',
      zh: '由纯函数定规模：normal / plan / foreman',
    },
    edge: true,
  },
  {
    dimension: { en: 'Multi-phase work', zh: '多阶段任务' },
    upstream: {
      en: 'Library only — no ordered-phase CLI',
      zh: '只有库，没有按阶段编排的 CLI',
    },
    pir: {
      en: 'pir task: phases, budget, checks, resumable',
      zh: 'pir task：阶段、预算、检查、可按 id 恢复',
    },
    edge: true,
  },
  {
    dimension: { en: 'Detached runs', zh: '脱离式运行' },
    upstream: null,
    pir: {
      en: 'pir jobs and pir foreman run survive the agent exiting',
      zh: 'pir jobs 与 pir foreman run 在智能体退出后继续运行',
    },
    edge: true,
  },
  {
    dimension: { en: 'Review gate', zh: '审查门禁' },
    upstream: null,
    pir: {
      en: 'An independent reviewer returns PASS/FAIL per result',
      zh: '独立 reviewer 对每个结果给出 PASS/FAIL',
    },
    edge: true,
  },
  {
    dimension: { en: 'Sessions', zh: '会话' },
    upstream: {
      en: 'JSONL in the agent dir',
      zh: '智能体目录下的 JSONL',
    },
    pir: {
      en: 'Same JSONL — files open in both',
      zh: '同一份 JSONL，两边都能打开',
    },
    edge: false,
  },
  {
    dimension: { en: 'Protocol', zh: '协议' },
    upstream: {
      en: 'JSON Lines RPC',
      zh: 'JSON Lines RPC',
    },
    pir: {
      en: 'JSON Lines RPC, protocol v{protocol}',
      zh: 'JSON Lines RPC，协议 v{protocol}',
    },
    edge: false,
  },
  {
    dimension: { en: 'Extensions', zh: '扩展' },
    upstream: {
      en: 'JS/TS on V8',
      zh: 'JS/TS，运行在 V8 上',
    },
    pir: {
      en: 'Same extensions on embedded QuickJS (AOT)',
      zh: '同样的扩展，跑在内嵌 QuickJS 上（AOT）',
    },
    edge: false,
  },
]

export interface Bar {
  label: Localized
  value: number
  /** Pre-formatted for the axis label, e.g. 77.5 MiB. */
  display: string
  /** Highlight the bar the page is arguing for. */
  emphasis?: boolean
}

export interface Chart {
  id: string
  title: Localized
  caption: Localized
  unit: string
  bars: Bar[]
  /** Where the numbers come from, shown verbatim under the chart. */
  source: string
  /** Lower is better for size/memory; higher is better for none. */
  lowerIsBetter: boolean
}

export const charts: Chart[] = [
  {
    id: 'lanes',
    title: {
      en: 'The same task, one lane per run',
      zh: '同一个任务，三条路线',
    },
    caption: {
      en: 'Identical prompt, gateway and model — only the lane differs. The spread is 3–5×, and the lanes are not ordered by size: plan came out dearer than foreman in the last run. That is why lane choice is a measured function, not "bigger task, heavier lane".',
      zh: '同样的 prompt、同样的网关和模型，只有路线不同。差距是 3–5 倍，而且路线并不按任务大小排序：上一轮 plan 比 foreman 还贵。所以选路线是一个被测过的函数，而不是「任务大就用重路线」。',
    },
    unit: 'tok',
    bars: [
      { label: { en: 'normal — 11 turns', zh: 'normal — 11 轮' }, value: 273035, display: '273k tok', emphasis: true },
      { label: { en: 'plan — 21 turns', zh: 'plan — 21 轮' }, value: 484315, display: '484k tok' },
      { label: { en: 'foreman — 47 turns', zh: 'foreman — 47 轮' }, value: 724832, display: '725k tok' },
    ],
    source: 'RESULTS.md (三模式 A/B) · N=1, debug, 2026-11-20',
    lowerIsBetter: true,
  },
  {
    id: 'binary',
    title: {
      en: 'Release binary size, by what you actually need',
      zh: '按实际需要构建的 release 二进制大小',
    },
    caption: {
      en: 'One crate, five shapes. The full agent is the default; an embed that only needs the agent loop is an order of magnitude smaller. There is no second “light binary” to download — the same source builds all of them.',
      zh: '同一个 crate，五种形态。完整智能体是默认值；只嵌入 agent loop 的构建要小一个数量级。并不存在另一个「精简二进制」需要下载——这些都由同一份源码构建。',
    },
    unit: 'MiB',
    bars: [
      { label: { en: 'sdk only, no tool', zh: '仅 sdk，无工具' }, value: 8.67, display: '8.67 MiB', emphasis: true },
      { label: { en: 'sdk + session + skills + tool', zh: 'sdk + session + skills + 一个工具' }, value: 9.15, display: '9.15 MiB' },
      { label: { en: 'above + provider-openai', zh: '以上 + provider-openai' }, value: 10.11, display: '10.11 MiB' },
      { label: { en: 'pir-minimal, zero features', zh: 'pir-minimal，零 feature' }, value: 12.74, display: '12.74 MiB' },
      { label: { en: 'pir, full (default)', zh: 'pir，full（默认）' }, value: 77.48, display: '77.5 MiB' },
    ],
    source:
      'first three: docs/sdk.md (opt-level "s", fat LTO, one CGU) · last two: default release (opt-level 3, thin LTO, stripped), measured 2026-12-11 by scripts/perf/site_facts.py. Consumer profile labels record the measured feature set; the in-repo SDK examples now also enable `sdk-testkit` for their scripted provider.',
    lowerIsBetter: true,
  },
  {
    id: 'memory',
    title: {
      en: 'Memory after 1,000 rounds, same workload',
      zh: '同一负载跑 1,000 轮之后的内存',
    },
    caption: {
      en: 'The default keeps the whole transcript resident, so memory grows with the session. The bounded live-tail mode keeps a fixed window and stays flat — the same 1,000-round soak, two configurations.',
      zh: '默认配置把整份会话常驻内存，所以内存随会话增长。有上限的 live-tail 模式只保留固定窗口，因此保持平稳——同样 1,000 轮压测，两种配置。',
    },
    unit: 'MiB',
    bars: [
      { label: { en: 'live_session_tail(64 KiB, 128)', zh: 'live_session_tail(64 KiB, 128)' }, value: 34.05, display: '34.05 MiB', emphasis: true },
      { label: { en: 'whole-history residency (default)', zh: '整份历史常驻（默认）' }, value: 101.78, display: '101.78 MiB' },
    ],
    source: 'docs/sdk.md, R56 arms (debug harness, real tools/builtins)',
    lowerIsBetter: true,
  },
  {
    id: 'request',
    title: {
      en: 'Fixed request payload paid on every turn',
      zh: '每一轮都要付出的固定请求体积',
    },
    caption: {
      en: 'The recurring cost is the request, not the binary. Declaring fewer tools for a small task is the cheap half of “efficient”, and it needs no second build.',
      zh: '持续的成本在请求里，不在二进制里。小任务少声明几个工具，就是「高效」里便宜的那一半，而且不需要另建一个构建。',
    },
    unit: 'B',
    bars: [
      { label: { en: 'zero-feature minimal', zh: '零 feature 的 minimal' }, value: 767, display: '767 B' },
      { label: { en: 'small-task lane (4–6 tools)', zh: '小任务路线（4–6 个工具）' }, value: 9000, display: '≈9,000 B', emphasis: true },
      { label: { en: 'full default (12 tools)', zh: 'full 默认（12 个工具）' }, value: 20381, display: '20,381 B' },
    ],
    source: 'measured request-payload captures (0.3.4 baseline)',
    lowerIsBetter: true,
  },
]

/**
 * The landing-page "pi vs pir" strip.
 *
 * Deliberately narrower than `compareRows`: six rows a reader can scan in one
 * pass, each with a short noun phrase on both sides. The full matrix stays on
 * Features; this is the pitch.
 */
export interface VersusRow {
  dimension: Localized
  upstream: Localized
  pir: Localized
  /** True when upstream has no such surface at all. */
  absent?: boolean
}

export const versusRows: VersusRow[] = [
  {
    dimension: { en: 'Runtime', zh: '运行时' },
    upstream: { en: 'Node.js ≥ 22.19.0 + npm tree', zh: 'Node.js ≥ 22.19.0 加 npm 依赖树' },
    pir: { en: 'One native binary — no V8 in the process', zh: '单个原生二进制，进程里没有 V8' },
  },
  {
    dimension: { en: 'Install', zh: '安装' },
    upstream: { en: 'npm install + bin shim', zh: 'npm install 加 bin shim' },
    pir: { en: 'One script or one archive', zh: '一条脚本或一个压缩包' },
  },
  {
    dimension: { en: '“Done” means', zh: '「做完了」意味着' },
    upstream: { en: 'The model says so', zh: '模型说做完了' },
    pir: { en: '--check exited 0 after the last edit, else 3', zh: '--check 在最后一次修改后以 0 退出，否则 3' },
  },
  {
    dimension: { en: 'Long tasks', zh: '长任务' },
    upstream: { en: 'Library only — no ordered-phase CLI', zh: '只有库，没有按阶段编排的 CLI' },
    pir: { en: 'pir task: phases, budget, checks, resumable', zh: 'pir task：阶段、预算、检查、可恢复' },
  },
  {
    dimension: { en: 'Detached runs', zh: '脱离式运行' },
    upstream: { en: 'Not available', zh: '不存在' },
    pir: { en: 'jobs and foreman survive the agent exiting', zh: 'jobs 与 foreman 在智能体退出后继续运行' },
    absent: true,
  },
  {
    dimension: { en: 'Review gate', zh: '审查门禁' },
    upstream: { en: 'Not available', zh: '不存在' },
    pir: { en: 'An independent reviewer returns PASS/FAIL', zh: '独立 reviewer 给出 PASS/FAIL' },
    absent: true,
  },
]

export interface VersusStat {
  value: string
  label: Localized
}

export const versusStats: VersusStat[] = [
  { value: '0', label: { en: 'V8 processes in the runtime', zh: '运行时里的 V8 进程' } },
  { value: '1', label: { en: 'binary to install', zh: '个二进制要安装' } },
  { value: '3', label: { en: 'exit code for an unverified run', zh: '未验证运行的退出码' } },
]

export const versusCopy = {
  eyebrow: { en: 'pi vs pir', zh: 'pi 与 pir' },
  title: {
    en: 'Same agent. No Node. A different definition of done.',
    zh: '同一个智能体，不要 Node，也不接受口头完成。',
  },
  lead: {
    en: 'pir tracks pi commit for commit and keeps its sessions, protocol and extension model. What changes is the runtime, and what decides a run is finished.',
    zh: 'pir 逐提交跟随 pi，并保留它的会话、协议与扩展模型。改变的是运行时，以及「一次运行算不算完成」的判定。',
  },
  upstream: { en: 'pi / upstream', zh: 'pi / 上游' },
  ours: { en: 'pir', zh: 'pir' },
  absent: { en: 'not present upstream', zh: '上游不存在' },
  cta: { en: 'See the full comparison', zh: '查看完整对比' },
  costNote: {
    en: 'The same task in three lanes costs 273k / 484k / 725k tokens — a 3–5× spread. Lane choice is a measured function, not a guess.',
    zh: '同一个任务在三条路线上的成本是 273k / 484k / 725k token——3–5 倍差距。选路线是一个被测过的函数，不是猜的。',
  },
}

/**
 * The inherited ecosystem.
 *
 * The landing page says what changed; this says what deliberately did not.
 * The claim is structural, not aspirational: extensions are modules against
 * the same `pi` API, discovered from the same paths, packaged with the same
 * `package.json` "pi" manifest — so a pi extension or npm package is installed
 * with `pir install` and loads without a port. The Node surface those modules
 * touch is implemented in Rust behind QuickJS; the landing page does not need
 * the shim matrix, only the fact that no Node process exists.
 */
export const ecosystem = {
  eyebrow: { en: 'Inherited, not ported', zh: '继承，不是移植' },
  title: {
    en: 'The plugin ecosystem is inherited, not rewritten.',
    zh: '插件生态是继承的，不是重写的。',
  },
  lead: {
    en: 'An extension is a JS/TS module written against the same `pi` API, discovered from the same directories, and packaged with the same `package.json` manifest. There is no pir-specific plugin format and no porting step.',
    zh: '扩展就是针对同一套 pi API 写的 JS/TS 模块：从同样的目录发现，用同一份 package.json 清单打包。没有 pir 专属的插件格式，也没有移植步骤。',
  },
  items: [
    {
      k: 'API',
      v: {
        en: 'registerTool, registerCommand, hooks, ctx — same names and shapes',
        zh: 'registerTool、registerCommand、hooks、ctx——名字与形状都一样',
      },
    },
    {
      k: 'Packages',
      v: {
        en: 'package.json “pi” manifest; npm, git or local sources',
        zh: 'package.json 的 pi 清单；npm、git 或本地来源',
      },
    },
    {
      k: 'Discovery',
      v: {
        en: '.pi/extensions, the agent dir, installed packages',
        zh: '.pi/extensions、智能体目录、已安装的包',
      },
    },
  ],
  note: {
    en: 'Extensions run on an embedded QuickJS runtime, with the Node built-ins they use — fs, path, child_process, zlib, sqlite — implemented in Rust. No Node, no npm at runtime.',
    zh: '扩展跑在内嵌 QuickJS 上，它们用到的 Node 内置模块——fs、path、child_process、zlib、sqlite——由 Rust 实现。运行时不需要 Node，也不需要 npm。',
  },
  href: '/docs/extensions',
  cta: { en: 'Read the extension API', zh: '扩展 API' },
}

/**
 * The task-cost A/B matrix (2026-11-17, N=3 per task).
 *
 * This is the measurement the landing page deliberately does not headline,
 * because it does not favour pir: both arms completed 30/30, and upstream used
 * fewer tokens, turns, tools and wall-clock time in total. It is on the site
 * anyway — a benchmark page that hides the unflattering run is not evidence.
 * The one class pir won on tokens is long tasks, and it lost on wall time
 * there; the verdict copy says exactly that.
 */
export interface AbArm {
  tokens: number
  turns: number
  tools: number
  seconds: number
}

export interface AbRow {
  id: string
  label: Localized
  /** Completed runs out of attempted runs, e.g. 6/6. */
  runs: string
  pir: AbArm
  pi: AbArm
  /** Emphasize the all-tasks total row. */
  total?: boolean
}

export interface AbMatrixData {
  eyebrow: Localized
  title: Localized
  lead: Localized
  columns: {
    taskClass: Localized
    runs: Localized
    tokens: Localized
    time: Localized
  }
  rows: AbRow[]
  verdictLabel: Localized
  verdict: Localized
  qualityLabel: Localized
  quality: Localized
  limit: Localized
  source: Localized
}

export const abMatrix: AbMatrixData = {
  eyebrow: { en: 'A/B · the same 30 tasks', zh: 'A/B · 同样 30 个任务' },
  title: {
    en: 'Both agents, the same 30 tasks, one matrix.',
    zh: '两个智能体，同样 30 个任务，一张矩阵。',
  },
  lead: {
    en: 'Four task classes, three repetitions each, one model and gateway, isolated agent dirs. Both arms completed every run — the difference is what it cost.',
    zh: '四类任务、每类三次重复、同一模型与网关、隔离的 agent 目录。两臂都完成了每一次运行——差别在成本。',
  },
  columns: {
    taskClass: { en: 'task class', zh: '任务类别' },
    runs: { en: 'runs', zh: '通过' },
    tokens: { en: 'tokens', zh: 'token' },
    time: { en: 'wall time', zh: '墙钟时间' },
  },
  rows: [
    {
      id: 'short',
      label: { en: 'Short tasks', zh: '短任务' },
      runs: '6/6',
      pir: { tokens: 87200, turns: 33, tools: 35, seconds: 77.7 },
      pi: { tokens: 62625, turns: 27, tools: 26, seconds: 59.8 },
    },
    {
      id: 'long',
      label: { en: 'Long tasks', zh: '长任务' },
      runs: '6/6',
      pir: { tokens: 880827, turns: 72, tools: 93, seconds: 573.4 },
      pi: { tokens: 1214427, turns: 65, tools: 89, seconds: 446.3 },
    },
    {
      id: 'qa',
      label: { en: 'QA', zh: 'QA' },
      runs: '9/9',
      pir: { tokens: 2696004, turns: 118, tools: 175, seconds: 553.2 },
      pi: { tokens: 1741543, turns: 104, tools: 162, seconds: 475.0 },
    },
    {
      id: 'real',
      label: { en: 'Real projects', zh: '真实项目' },
      runs: '9/9',
      pir: { tokens: 528869, turns: 66, tools: 71, seconds: 206.0 },
      pi: { tokens: 393543, turns: 57, tools: 68, seconds: 191.3 },
    },
    {
      id: 'total',
      label: { en: 'All 30', zh: '合计 30' },
      runs: '30/30',
      pir: { tokens: 4192900, turns: 289, tools: 374, seconds: 1410.3 },
      pi: { tokens: 3412138, turns: 253, tools: 345, seconds: 1172.4 },
      total: true,
    },
  ] satisfies AbRow[],
  verdictLabel: { en: 'Cost.', zh: '成本.' },
  verdict: {
    en: 'Relative to pir’s total, upstream used 19% fewer tokens and 17% less wall time — and fewer turns (253 vs 289 across all 60 runs) and tools (345 vs 374). Relative to pi, pir spent 23% more tokens and 20% more wall time. The one class where pir spent fewer tokens was long tasks — 881k against 1.21M — but it took 29% longer there.',
    zh: '以上游相对 pir 的总量计算，上游少用 19% 的 token、少花 17% 的墙钟时间，轮次（253 对 289，60 次运行合计）与工具调用（345 对 374）也更少。换算成 pi 的基准，pir 多用 23% token、多花 20% 墙钟时间。pir 唯一在 token 上更省的一类是长任务——881k 对 1.21M——但耗时多 29%。',
  },
  qualityLabel: { en: 'Quality.', zh: '质量。' },
  quality: {
    en: 'Both arms passed 30/30; every coding fixture verified with exit 0 and no test files were modified. QA citations were slightly more accurate for pir: 10.6% invalid (37/349) versus 13.0% (51/391).',
    zh: '两臂都是 30/30；每个编码 fixture 都以退出码 0 通过验证，未修改测试文件。QA 引用准确率 pir 略高：无效 10.6%（37/349），pi 为 13.0%（51/391）。',
  },
  limit: {
    en: 'N=3 per task, one model and gateway. Task-level direction flips between runs — an earlier N=1 run had pir ahead — so this is not a general performance claim, only what these 30 tasks cost on this date.',
    zh: '每个任务 N=3，单一模型与网关。任务级方向会在不同运行间翻转——更早的一次 N=1 运行里 pir 反而领先——所以这不是普遍性能结论，只是这 30 个任务在当天的成本。',
  },
  source: {
    en: 'RESULTS.md · 2026-11-17 four-class matrix · N=3 · tinygate / deepseek-v4.1-flash',
    zh: 'RESULTS.md · 2026-11-17 四类任务矩阵 · N=3 · tinygate / deepseek-v4.1-flash',
  },
}

/**
 * The recent single-run A/Bs, for contrast with the N=3 matrix above.
 *
 * Same task, same two arms, one run each. The direction flips: the 2026-11-20
 * provider-2 run put pir normal at 38% of pi's tokens, and the next three runs
 * put pi ahead. That spread is exactly why the matrix — not the newest row —
 * is the headline.
 */
export interface AbRecentArm {
  tokens: number
  turns: number
  seconds: number
}

export interface AbRecentRow {
  id: string
  date: string
  context: Localized
  pir: AbRecentArm
  pi: AbRecentArm
}

export const abRecent = {
  title: { en: 'The newest single runs disagree', zh: '最新的单次运行并不一致' },
  lead: {
    en: 'Same task, same two arms, one run each. The 2026-11-20 provider-2 run put pir normal at 38% of pi’s tokens; the next three runs went the other way. That is the variance the N=3 matrix above averages out. Each cell is tokens / turns / wall time.',
    zh: '同一任务、同样两臂，每次只跑一遍。2026-11-20 的 provider-2 那一轮里，pir normal 的 token 只有 pi 的 38%；随后三轮又翻向另一边。这就是上面的 N=3 矩阵在平均掉的方差。每格依次是 token / 轮次 / 墙钟时间。',
  },
  columns: {
    run: { en: 'run', zh: '运行' },
    pir: { en: 'pir normal', zh: 'pir normal' },
    pi: { en: 'pi', zh: 'pi' },
    winner: { en: 'lower tok', zh: 'token 更低' },
  },
  rows: [
    {
      id: 'provider2',
      date: '2026-11-20',
      context: { en: 'provider-2', zh: 'provider-2' },
      pir: { tokens: 1602721, turns: 17, seconds: 635 },
      pi: { tokens: 4177643, turns: 67, seconds: 1162 },
    },
    {
      id: 'tinygate',
      date: '2026-11-20',
      context: { en: 'tinygate', zh: 'tinygate' },
      pir: { tokens: 472076, turns: 19, seconds: 511 },
      pi: { tokens: 139389, turns: 10, seconds: 211 },
    },
    {
      id: 'gatefix',
      date: '2026-11-21',
      context: { en: 'gate fix', zh: '门禁修复' },
      pir: { tokens: 418733, turns: 15, seconds: 356 },
      pi: { tokens: 251933, turns: 12, seconds: 183 },
    },
    {
      id: 'planrun',
      date: '2026-11-21',
      context: { en: 'plan runtime', zh: 'plan 运行时验证' },
      pir: { tokens: 452144, turns: 16, seconds: 611 },
      pi: { tokens: 242571, turns: 14, seconds: 240 },
    },
  ] satisfies AbRecentRow[],
  source: {
    en: 'RESULTS.md · 2026-11-20/21 single-run A/Bs · normal lane vs pi · N=1',
    zh: 'RESULTS.md · 2026-11-20/21 单次运行 A/B · normal 路线对 pi · N=1',
  },
}

/**
 * Facts you can re-measure on the machine you are reading this on.
 *
 * The previous version of this block compared session-reopen milliseconds
 * against upstream pi. Those numbers came from a planning document rather than
 * a measurement, and they had drifted badly: the page said 93 MB for a binary
 * that had become 77.5 MiB, and 152 ms for a cold start that measures 10.6 ms.
 * It also could not be reproduced by a reader, because the upstream npm tree is
 * not vendored here.
 *
 * What replaced it is four numbers that `python -I scripts/perf/site_facts.py`
 * prints from any checkout, plus the exact command and the measurement date on
 * the page. A row that needs upstream would be unverifiable, so there is no
 * upstream column — the honest comparison is the one a reader can run.
 *
 * The scope note keeps the one thing that is *not* in this block visible: on the
 * 30-task coding A/B, pir spends more tokens and wall time than pi. That is on
 * the Features page in full and is not contradicted by any number here.
 */
export interface PerfStat {
  /** The measured value, already formatted (e.g. `77.5 MiB`). */
  value: string
  /** What it is, and how it is obtained. */
  label: Localized
  /** A single lowercase unit for the sparkline-free card layout. */
  note: Localized
}

export const perfCompare = {
  eyebrow: { en: 'Measured · re-run it yourself', zh: '实测 · 你可以自己复现' },
  title: {
    en: 'Four numbers, one command, no trust required.',
    zh: '四个数字，一条命令，不需要相信我们。',
  },
  lead: {
    en: 'Every value below is printed by a script in this repository, on the machine that built the binary. Copy the command and you get the same shape of answer — the date and the host are shown because they are the only things that legitimately differ.',
    zh: '下面每个数值都由仓库里的脚本在本机打印出来。复制那条命令，你会得到同样形态的答案——页面标出日期与主机，因为那是唯一允许不同的东西。',
  },
  facts: [
    {
      value: '77.48 MiB',
      label: {
        en: 'one release binary — no Node tree beside it, no runtime to install',
        zh: '单个 release 二进制——旁边没有 Node 依赖树，也不需要安装运行时',
      },
      note: { en: 'stat() on target/release/pir', zh: 'target/release/pir 的 stat()' },
    },
    {
      value: '~10 ms',
      label: {
        en: 'cold start: spawn, parse arguments, exit (`--version`), median of fresh processes; 9–11 ms across runs',
        zh: '冷启动：启动进程、解析参数、退出（`--version`），多次全新进程的中位数；各次运行在 9–11 ms 之间',
      },
      note: {
        en: 'per-process spawn, warmups discarded — a timing, so it moves a little',
        zh: '每次全新进程，预热已丢弃——是计时，会在小范围内浮动',
      },
    },
    {
      value: '436',
      label: {
        en: 'packages in the default dependency closure — what an embedder inherits',
        zh: '默认 feature 依赖闭包中的包数——嵌入方所继承的全部',
      },
      note: { en: 'cargo tree -e normal', zh: 'cargo tree -e normal' },
    },
    {
      value: '149',
      label: {
        en: 'packages for `--features sdk` alone, the embed-only surface',
        zh: '仅 `--features sdk` 时的包数，纯嵌入面',
      },
      note: { en: 'cargo tree -e normal --features sdk', zh: 'cargo tree -e normal --features sdk' },
    },
  ] satisfies PerfStat[],
  reproduce: {
    command: 'cargo build --release --bin pir && python -I scripts/perf/site_facts.py',
    note: {
      en: 'Measured 2026-12-11 on Windows 11 / AMD64, 16 cores. Re-running on your host will differ in the absolute values — that is expected; the ratios and the dependency counts will not.',
      zh: '2026-12-11 在 Windows 11 / AMD64、16 核上测得。在你自己的机器上重跑，绝对值会不同——这是预期的；依赖计数不会变。',
    },
  },
  scope: {
    en: 'What this block is not: a task-cost comparison. On the 30-task coding matrix pir spent 23% more tokens and 20% more wall time than pi in total — that matrix is on Features in full, and no number above contradicts it. These four rows measure process overhead and dependency surface only.',
    zh: '这个区块不做什么：任务成本对比。在 30 项编码任务矩阵里，pir 总计多用 23% 的 token、多花 20% 的墙钟时间——完整矩阵在 Features 页，上面没有任何数字与之矛盾。这四行只衡量进程开销与依赖面。',
  },
  cta: { en: 'See the full task-cost matrix', zh: '查看完整任务成本矩阵' },
}
