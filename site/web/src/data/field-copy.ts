export const fieldCopy = {
  eyebrow: { en: 'A real run, not a demo', zh: '一次真实运行，不是演示' },
  title: {
    en: 'Watch it finish a job, then look at what it actually wrote.',
    zh: '看它把一件活干完，再看它到底写出了什么。',
  },
  lead: {
    en: 'Everything on this page came from one session against a real model on a real provider: a bug fixed and tests run, a plan approved and implemented. Nothing here is a mock-up. You can read the files it produced and the screens it painted, then run the same thing yourself with the commands on the report page.',
    zh: '这一页的内容全部来自一个真实会话：接真 provider、用真模型，修一个 bug 并跑测试，提交、批准并实现一个 plan。没有一处是示意。你可以读到它产出的文件、它画出的屏幕，也能用报告页上的命令自己跑一遍。',
  },
  scoreLabel: { en: 'jobs run', zh: '跑过的任务' },
  cleanExits: { en: 'finished cleanly', zh: '干净收尾' },
  real: { en: 'on a real provider', zh: '接真 provider' },
  hermetic: { en: 'no model spend', zh: '零模型消耗' },
  diskGated: { en: 'checked against files', zh: '以文件为准' },
  mediansTitle: { en: 'The same run’s overhead', zh: '同一次运行的开销对比' },
  mediansNote: {
    en: 'pir / pi, lower is better. Hidden-test medians from the same campaign, stall-free runs only.',
    zh: 'pir / pi，越低越好。来自同一次对比的隐藏测试中位数，只取无卡顿的运行。',
  },
  metrics: {
    input: { en: 'input', zh: '输入' },
    output: { en: 'output', zh: '输出' },
    cacheRead: { en: 'cache read', zh: '缓存命中' },
    total: { en: 'total tokens', zh: '总 token' },
    hit: { en: 'prompt cache hit', zh: '提示词缓存命中' },
    turns: { en: 'turns', zh: '轮次' },
  },
  scoreNote: {
    en: 'Every job below ran to a clean exit. The line under the count separates the ones that talked to a real provider from the interface-only runs that cost nothing.',
    zh: '下面每一件活都干净收尾。计数下面那行把接真 provider 的，和只压界面的零成本运行分开。',
  },
  proofsTitle: { en: 'What it left on disk', zh: '它在磁盘上留下了什么' },
  proofsLead: {
    en: 'Each line is a check the run had to satisfy before it counted as done — a file with the right contents, a test that exited 0, a reviewer that actually came back. A summary on screen cannot fake these.',
    zh: '下面每一行，都是那次运行要真正满足、才算做完的检查：内容正确的文件、退出码为 0 的测试、真的返回了结论的 reviewer。屏幕上的一句总结伪造不了这些。',
  },
  costTitle: { en: 'What the job cost', zh: '这件活花了多少' },
  costNote: {
    en: 'Real, billable tokens only — the interface-only runs are left out. Hit rate is the share of prompt tokens served from cache, so it is the number that decides what a long session costs you.',
    zh: '只算真实计费的 token，只压界面的运行已剔除。命中率是被缓存命中的提示词占比——它才决定一个长会话到底花你多少钱。',
  },
  cacheTitle: { en: 'A follow-up question is nearly free', zh: '追问一句几乎是免费的' },
  legendCumulative: { en: 'running total', zh: '累计' },
  legendPerTurn: { en: 'this turn', zh: '本轮' },
  turnWord: { en: 'turn {n}', zh: '第 {n} 轮' },
  secondTurnNote: {
    en: '{turn}: {input} new tokens against {cached} already cached — {hit} on that turn alone.',
    zh: '第 {turn} 轮：新增 {input} 个 token，另有 {cached} 个直接命中缓存——这一轮命中率 {hit}。',
  },
  cacheLead: {
    en: 'The same session, two turns: the first question from cold, the second one related. Each grey dot is what that turn actually paid; the accent line is the running total. The second turn sent 77 new tokens and reused thousands it had already paid for.',
    zh: '同一个会话的两轮：第一轮从冷启动问起，第二轮接着问相关的事。灰点是那一轮实际付出的比例，主色线是累计值。第二轮只发了 77 个新 token，其余几千个都是上一轮已经付过、被缓存复用的。',
  },
  framesTitle: { en: 'The same job, three moments', zh: '同一件活，三个瞬间' },
  framesLead: {
    en: 'You submit a plan, you approve it, you get the work back. These are the three screens from that one session, exactly as the terminal drew them.',
    zh: '你提交一个 plan，你批准它，然后拿回做好的活。下面是那次会话里的三个屏幕，就是终端当时画出来的样子。',
  },
  qualityNote: {
    en: 'One thing to know before you rely on delegation: asked in plain prose to hand two jobs to two workers, the model sometimes declines and just does the work itself, even though the tool is right there. If delegation matters to you, run in foreman mode — there the hand-off is part of the contract, not a suggestion.',
    zh: '依赖委派之前要知道一件事：用普通一句话让它把两件事派给两个 worker 时，模型有时会拒绝、干脆自己干，尽管工具就在手边。如果委派对你重要，就用 foreman 模式——在那里，交办是契约的一部分，不是建议。',
  },
  limit: {
    en: 'One model on one provider, on one machine. This is what happened in this run, not a benchmark you should average over; for repetition, see the task comparison on the Features page.',
    zh: '单模型、单 provider、单机器。这是这一次运行里发生的事，不是可以用来做平均的基准；要看重复性，请到特性页的任务对比。',
  },
  source: {
    en: 'Every figure generated from the run’s own output files',
    zh: '每个数字都由这次运行的产出文件生成',
  },
  cta: { en: 'See how to reproduce it', zh: '看怎么自己复现' },
  href: '/docs/field-verification',

  quality: {
    eyebrow: { en: 'Head to head · blind tests', zh: '直接对比 · 盲测' },
    title: {
      en: 'Two agents, eight tasks, tests neither one could see.',
      zh: '两个智能体、八个任务、一套它们都看不到的测试。',
    },
    lead: {
      en: 'Each task comes with a hidden test suite in a directory the agent cannot reach, so a task only counts if the code really works. The suite is checked first against a known-good implementation (it must pass) and against the starting stub (it must fail), so the scores mean something. pir against upstream pi, same model.',
      zh: '每个任务都配一套隐藏测试，放在智能体够不到的目录里，所以只有代码真的能用才算过。测试先拿一份已知正确的实现跑（必须全过），再拿起始骨架跑（必须不过），这样分数才有意义。下面是 pir 与上游 pi 在同一模型下的对比。',
    },
    columns: {
      task: { en: 'task', zh: '任务' },
      pir: { en: 'pir', zh: 'pir' },
      pi: { en: 'pi', zh: 'pi' },
    },
    totalLabel: { en: 'All tasks', zh: '全部任务' },
    mediansTitle: { en: 'Cost of the same run', zh: '同一次运行的开销' },
    mediansNote: {
      en: 'Lower is better on every row, pir / pi. A run that stalled before its first token is left out of these averages, but its score still counts.',
      zh: '每一行都是越低越好，pir / pi。第一个 token 之前就卡住的运行不进这些平均值，但分数仍然计入。',
    },
    verdict: {
      en: 'The two columns trade places depending on what you ask. One is cheaper per task; the other gets more of the tests right. Both numbers are here because the choice between them is yours, not ours.',
      zh: '谁赢取决于你问的是什么：一臂每任务更省，另一臂做对的测试更多。两组数字都摆在这里，因为在这两者之间选哪一个，是你的决定，不是我们的。',
    },
    limit: {
      en: 'One model on one provider, one run per task. Read a gap on a single task as something worth reproducing, not a settled fact.',
      zh: '单模型、单 provider，每任务跑一次。单个任务上的差距，请当成值得自己复现一遍的线索，而不是既定结论。',
    },
  },
}