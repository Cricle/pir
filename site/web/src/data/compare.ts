/**
 * The upstream comparison and the measured charts.
 *
 * Every claim here is checkable against this repository or against the
 * upstream checkout the port was audited against (pi v1.5.2, commit
 * b4afdddf44). Facts that cannot be sourced are not on this page — that is
 * why there is no "N× faster" headline anywhere: the model-token A/B matrix in
 * RESULTS.md came out *in upstream's favour* on several task classes, and
 * quoting it as a win would be a lie.
 *
 *   - --check absent upstream: packages/coding-agent/src/cli/args.ts
 *   - no foreman / lane / jobs / task subcommand upstream: same file, plus
 *     grep -r foreman packages/ returns nothing
 *   - Node >= 22.19.0: packages/coding-agent/package.json engines
 *   - binary sizes / packages / startup / request payload:
 *     docs/0.3.4-plan.md §1.3–1.4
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
      en: 'JSON Lines RPC, protocol v8',
      zh: 'JSON Lines RPC，协议 v8',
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
  /** Pre-formatted for the axis label, e.g. 73.3 MiB. */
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
    source: 'RESULTS.md via docs/0.3.4-plan.md §1.2 · N=1, debug, 2026-11-20',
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
      { label: { en: 'pir-minimal, zero features', zh: 'pir-minimal，零 feature' }, value: 13.7, display: '13.7 MiB' },
      { label: { en: 'pir, full (default)', zh: 'pir，full（默认）' }, value: 73.3, display: '73.3 MiB' },
    ],
    source: 'docs/sdk.md (opt-level "s", fat LTO, stripped) · docs/0.3.4-plan.md §1.3',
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
    source: 'docs/0.3.4-plan.md §1.3–1.4',
    lowerIsBetter: true,
  },
]
