/**
 * The three things the landing page leads with, after the verification floor.
 *
 * These are the surfaces upstream pi does not have at all — `--check`, detached
 * runs and an independent review gate — not a feature list. The full comparison
 * lives on the Features page, so the landing page stays a pitch rather than a
 * reference.
 */

import type { Localized } from './features'

export interface Highlight {
  id: string
  title: Localized
  body: Localized
  href: string
}

export const highlights: Highlight[] = [
  {
    id: 'proof',
    title: { en: 'Proof, not claims', zh: '证明，而不是声明' },
    body: {
      en: '`--check` turns “done” into a command that had to exit 0 after the last edit. There is no upstream equivalent.',
      zh: '`--check` 把「做完了」变成一条必须在最后一次修改后以 0 退出的命令。上游没有对应能力。',
    },
    href: '/docs/foreman',
  },
  {
    id: 'detached',
    title: { en: 'Runs that outlive the agent', zh: '比智能体活得更久的运行' },
    body: {
      en: '`pir jobs` and `pir foreman run` keep working after the agent exits, and are tracked across processes.',
      zh: '`pir jobs` 与 `pir foreman run` 在智能体退出后继续运行，并可跨进程追踪。',
    },
    href: '/docs/cli',
  },
  {
    id: 'review',
    title: { en: 'An independent review gate', zh: '独立的审查门禁' },
    body: {
      en: 'Foreman delegates implementation, then gates every result through a reviewer that returns PASS/FAIL.',
      zh: 'Foreman 负责分派实现，再让独立 reviewer 对每个结果给出 PASS/FAIL。',
    },
    href: '/docs/foreman',
  },
]
