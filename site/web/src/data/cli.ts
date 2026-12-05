/**
 * CLI facts, transcribed from docs/cli.md.
 *
 * The rule this file exists to enforce: **commands are never translated**.
 * `name`, `flag`, `code` and every command string are identical in both
 * locales — a Chinese reader copies the same `pir print --mode json` an English
 * reader does. Only the prose around them is `Localized`, so the page reads in
 * the reader's language without ever showing a translated command.
 */

import type { Localized } from './features'

export interface CommandRow {
  name: string
  purpose: Localized
}

export const subcommands: CommandRow[] = [
  {
    name: 'interactive',
    purpose: {
      en: 'The interactive TUI agent, spelled explicitly.',
      zh: '显式进入交互式 TUI 智能体。',
    },
  },
  {
    name: 'print',
    purpose: {
      en: 'Non-interactive run; `--mode json` switches to the JSONL event stream.',
      zh: '非交互式运行；`--mode json` 切换到 JSONL 事件流。',
    },
  },
  {
    name: 'task',
    purpose: {
      en: 'Durable multi-phase task with a budget and declared checks.',
      zh: '带预算与声明式检查的持久化多阶段任务。',
    },
  },
  {
    name: 'rpc',
    purpose: {
      en: 'JSON Lines RPC over stdin/stdout.',
      zh: '通过 stdin/stdout 的 JSON Lines RPC。',
    },
  },
  {
    name: 'server',
    purpose: {
      en: 'Remote session server; requires PIR_SERVER_AUTH_TOKEN.',
      zh: '远程会话服务端；需要 PIR_SERVER_AUTH_TOKEN。',
    },
  },
  {
    name: 'client',
    purpose: {
      en: 'Connect to a remote server and print its session count.',
      zh: '连接远程服务端并打印其会话数量。',
    },
  },
  {
    name: 'auth',
    purpose: {
      en: 'status, login, logout, check, print-api-key.',
      zh: 'status、login、logout、check、print-api-key。',
    },
  },
  {
    name: 'models',
    purpose: {
      en: 'List the provider registry or print the configured model.',
      zh: '列出 provider 目录，或打印当前配置的模型。',
    },
  },
  { name: 'session', purpose: { en: 'Print session storage status.', zh: '打印会话存储状态。' } },
  {
    name: 'sessions',
    purpose: {
      en: 'prune — delete sessions beyond the retention bounds.',
      zh: 'prune —— 删除超出保留边界的会话。',
    },
  },
  { name: 'jobs', purpose: { en: 'Detached background jobs.', zh: '脱离式的后台任务。' } },
  {
    name: 'checkpoint',
    purpose: {
      en: 'Per-session file checkpoints: list, restore, run.',
      zh: '按会话的文件检查点：list、restore、run。',
    },
  },
  {
    name: 'foreman',
    purpose: { en: 'Detached foreman runs and approvals.', zh: '脱离式的 foreman 运行与审批。' },
  },
  {
    name: 'mcp',
    purpose: {
      en: 'MCP server management: add, remove, check, login, logout.',
      zh: 'MCP 服务端管理：add、remove、check、login、logout。',
    },
  },
  {
    name: 'install',
    purpose: {
      en: 'Add a package source (git URL, npm:<name>, local path).',
      zh: '添加包来源（git URL、npm:<name>、本地路径）。',
    },
  },
  { name: 'remove', purpose: { en: 'Remove an installed package.', zh: '移除已安装的包。' } },
  {
    name: 'update',
    purpose: { en: 'Refresh packages, models or the binary itself.', zh: '刷新包、模型或二进制本身。' },
  },
  {
    name: 'list',
    purpose: {
      en: 'List installed packages from user and project settings.',
      zh: '列出用户与项目设置中的已安装包。',
    },
  },
  {
    name: 'config',
    purpose: {
      en: 'Package/resource listing and enable/disable.',
      zh: '包与资源的列举，以及启用/禁用。',
    },
  },
  {
    name: 'grep / sed',
    purpose: {
      en: 'Native grep/sed with a system-tool fallback and GNU exit codes.',
      zh: '原生 grep/sed，可回退到系统工具，保持 GNU 退出码。',
    },
  },
  { name: 'version', purpose: { en: 'Print version information.', zh: '打印版本信息。' } },
]

export interface FlagRow {
  flag: string
  effect: Localized
}

export const sessionFlags: FlagRow[] = [
  { flag: '-c, --continue', effect: { en: 'Continue the most recent session.', zh: '继续最近的会话。' } },
  { flag: '-r, --resume', effect: { en: 'Resume picker.', zh: '恢复选择器。' } },
  {
    flag: '--session <id|path>',
    effect: { en: 'Open a specific session.', zh: '打开指定的会话。' },
  },
  { flag: '--session-id <uuid>', effect: { en: 'Open an exact id.', zh: '按精确 id 打开。' } },
  { flag: '--fork <id|path>', effect: { en: 'Fork a session.', zh: '分叉一个会话。' } },
  {
    flag: '--no-session',
    effect: { en: 'Ephemeral: keep the run in memory.', zh: '临时运行：不落盘，只留在内存里。' },
  },
  {
    flag: '--no-context-files',
    effect: { en: 'Skip AGENTS.md / CLAUDE.md discovery.', zh: '跳过 AGENTS.md / CLAUDE.md 的发现。' },
  },
  {
    flag: '-e ./my-ext.ts',
    effect: { en: 'Load an extension for this run.', zh: '为本次运行加载一个扩展。' },
  },
]

export const jobCommands: string[] = [
  'pir jobs start -- <command...>',
  'pir jobs list',
  'pir jobs status <id>',
  'pir jobs wait <id> [--timeout S]',
  'pir jobs log <id> [--lines N]',
  'pir jobs reap <id>',
  'pir jobs kill <id>',
  'pir jobs clean [--older-than-days D | --all]',
]

export interface ExitRow {
  code: string
  meaning: Localized
}

export const exitCodes: ExitRow[] = [
  {
    code: '0',
    meaning: {
      en: 'The declared --check ran after the last mutation and exited 0.',
      zh: '声明的 --check 在最后一次修改之后执行，并以 0 退出。',
    },
  },
  {
    code: '1',
    meaning: {
      en: 'The request itself failed (stopReason: "error", or a truncated response).',
      zh: '请求本身失败（stopReason: "error"，或响应被截断）。',
    },
  },
  {
    code: '3',
    meaning: {
      en: 'The run finished UNVERIFIED: the declared check was never satisfied.',
      zh: '运行以 UNVERIFIED 结束：声明的检查从未被满足。',
    },
  },
]

/**
 * Identical in both locales on purpose — see the file header. The trailing
 * comments stay English, because a reader who copies the block into a terminal
 * is reading English anyway, and a translated command is a bug.
 */
export const baseline = `pir                          # interactive TUI agent
pir print "<prompt>"         # non-interactive single run
pir print --mode json "<p>"  # JSONL event stream
pir -p "<prompt>"            # --print shorthand`

export const taskExample = `pir task "port the duration parser" \\
  --phase plan="read the parser and list the cases" \\
  --phase build="implement and add tests" \\
  --budget-turns 40 \\
  --check "cargo test duration"`

export const foremanExample = `pir foreman run "split the config loader" \\
  --worktree --router inline --approvals manual`
