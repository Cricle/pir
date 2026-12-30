# Settings reference

`pir` reads settings from three scopes, later winning:

1. user — `~/.pi/agent/settings.json`
2. project — `<cwd>/.pi/settings.json` (trust-gated; see
   [remote.md](remote.md#project-trust))
3. local project — the same file with `-l`/`--local` writes

The authoritative shape is [`schemas/settings.schema.json`](../schemas/settings.schema.json)
(68 top-level keys besides `$schema`, validated with `deny_unknown_fields` where
noted). This page groups them by purpose; the schema's `description` fields
carry the exact semantics. Unknown keys are preserved, not rejected, except
inside MCP server config.

## Models and thinking

| Key | Purpose |
|---|---|
| `defaultProvider`, `defaultModel` | Default provider/model id |
| `enabledModels` | Model scope (same as `--models`) |
| `defaultThinkingLevel` | `off`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max` |
| `modelThinkingLevels` | Per-model thinking-level overrides |
| `thinkingBudgets` | Token budgets per thinking level |
| `hideThinkingBlock` | Collapse reasoning in the transcript |
| `notices.cacheMisses` | Notice when a response re-bills a significant part of the prompt cache |
| `notices.cacheWarming` | Show the cost of cache warming requests |
| `notices.compactionCosts` | Show the cost of compactions and branch summaries |
| `notices.reasoningDrops` | Notice when a provider drops reasoning items from a request |

`showCacheMissNotices` is the pre-v1.6.1 spelling: on every load it fans out to
all four `notices.*` flags (keys already set in `notices` win) and is then
deleted. The four flags all default to `false`.

## Tools

| Key | Purpose |
|---|---|
| `tools` | Per-tool execution settings. `commandTimeoutMs` (unset = 120 s default; `0` = no default timeout), `broadSearchGuard` (default true) |
| `defaultTools` | Default tool selection (same as `--tools`) |
| `performance` | `profile: "balanced" \| "efficient"` and its overrides ([settings.md](#performance-profiles)) |
| `npmCommand` | argv form used for npm lookup/install |
| `doubleEscapeAction` | What a double Escape does |

## Session and storage

| Key | Purpose |
|---|---|
| `sessionDir` | Session root override |
| `sessionRetention` | `enabled` (default false, run at startup), `maxAgeDays` (30), `maxSessions` (500), `maxBytes` (2 GiB) — drives `pir sessions prune` |
| `compaction` | `enabled` (true), `reserveTokens` (16384), `keepRecentTokens` (20000), `modelOverrides` keyed by exact `provider/modelId` |
| `branchSummary` | `reserveTokens` (16384); `skipPrompt` (false) skips the "Summarize branch?" prompt and defaults to no summary |
| `queueMode`, `steeringMode`, `followUpMode` | Input queueing (`one-at-a-time` vs `all`); `steeringMode` and `followUpMode` default to `one-at-a-time` |
| `checkpoint` (via `checkpoint` subcommand) | Per-session file checkpoint policy |

## Resources

| Key | Purpose |
|---|---|
| `packages` | Installed package sources |
| `extensions` | Extension enable/disable entries |
| `disabledBuiltinExtensions` | Builtins to skip |
| `defaultDisabledPackagesEnabled` | Opt in to packages pir keeps off (`@malinamnam/pi-phone`); **global scope only** |
| `skills`, `prompts`, `themes` | Resource path lists |
| `enableSkillCommands` | Register `/skill:<name>` |
| `extensionLimits` | Per-extension resource limits (project settings cannot loosen them) |

## Transport and providers

| Key | Purpose |
|---|---|
| `transport` | Provider transport tuning (`auto` by default) |
| `retry` | Retry policy: `enabled` (true), `maxRetries` (3), `baseDelayMs` (2000, exponential 2s/4s/8s), `maxAgentDelayMs` (60000), and `provider.timeoutMs` / `provider.maxRetries` / `provider.maxRetryDelayMs` (60000); `maxDelayMs` is deprecated in favor of `provider.maxRetryDelayMs` |
| `httpProxy`, `httpIdleTimeoutMs` | HTTP proxy and idle timeout |
| `websocketConnectTimeoutMs`, `websockets`, `cacheWarming` | WebSocket and cache-warming controls (`cacheWarming` defaults to `idle`) |
| `sessionShareDestination` | Where shared sessions go |

## Terminal and TUI

| Key | Purpose |
|---|---|
| `theme` | Theme name or path |
| `tuiMode` | Fullscreen vs inline |
| `fullscreenExitOutput`, `fullscreenScrollbar`, `fullscreenCopyOnSelect`, `fullscreenWheelScrollLines` | Fullscreen behavior |
| `keybindings` | Keybinding overrides ([tui.md](tui.md#keybindings); inspect the live map with `/keys` or `/keys check`) |
| `terminal` | Terminal capability overrides: `showImages` (true), `imageWidthCells` (60), `clearOnShrink` (false), `showTerminalProgress` (false), `hyperlinks`, `images`, `trueColor` |
| `images` | `autoResize` (true; resize to 2000x2000 max), `blockImages` (false; never send images to providers) |
| `markdown` | `codeBlockIndent`, `mermaid` (`streaming` by default) |
| `editorPaddingX`, `outputPad`, `autocompleteMaxVisible`, `showHardwareCursor` | Editor/layout |
| `externalEditor`, `shellPath`, `shellCommandPrefix`, `shellPool` | Shell and editor integration (`shellPool`: one long-lived pooled shell reused across calls, commands isolated in subshells) |
| `quietStartup`, `collapseChangelog` | Startup noise |

## Trust and telemetry

| Key | Purpose |
|---|---|
| `defaultProjectTrust` | Default for untrusted projects |
| `deviceId`, `trackingId` | Identity for telemetry |
| `enableInstallTelemetry`, `enableAnalytics` | Anonymous telemetry opt-ins |
| `warnings` | Warning suppression |
| `lastChangelogVersion` | Changelog bookkeeping |

## Builtins

| Key | Purpose |
|---|---|
| `memory` | `memory` builtin store policy ([builtins.md](builtins.md#memory)) |
| `codemode` | `codemode` sandbox limits ([extensions.md](extensions.md#code-mode)) |
| `treeFilterMode` | `/tree` filtering |

## Performance profiles

`thinkingBudgets` sets per-level thinking token budgets
(`minimal`/`low`/`medium`/`high`) forwarded to providers that accept a
thinking-budget field; unset uses each adapter's own defaults.

`performance.profile` selects `balanced` (the default) or `efficient`.
`efficient` is intended for cost/latency-sensitive unattended runs. It selects
these defaults (each field can be overridden):

| Setting | Efficient default |
|---|---:|
| `toolResultMaxBytes` | 24 KiB |
| `read`/`bash` output cap | 1,000 lines / 24 KiB |
| `softTurnBudget` | 24 turns |
| `hardTurnBudget` | 48 turns |
| `maxTotalTokens` | 250,000 |
| `subagentMaxTurns` | 100 |
| `subagentMaxTotalTokens` | 100,000 |
| `contextFilesMaxBytes` | 64 KiB |
| bash command timeout | 30 s |
| broad-search guard | on in every profile |

Three ways to select it, in increasing scope:

| Where | How | Reaches output caps? |
|---|---|---|
| Per invocation | `pir --perf-profile efficient …` | yes |
| Per process | `PIR_PERF_PROFILE=efficient pir …` | yes |
| Per project | `"performance": {"profile": "efficient"}` | **no** |

The settings-file form selects the turn, token and context budgets but not the
tool-output caps, because those are applied by the CLI layer before a settings
file is resolved. Set `PIR_TOOL_OUTPUT_MAX_*` if a settings-file profile must
also shrink tool output.

`efficient`'s implicit tool selection is the upstream core four (`read`,
`bash`, `edit`, `write`); every other registered tool remains reachable through
`--tools`, `tool_search`, MCP, or nested calls. `tools.broadSearchGuard`
(default `true`) rejects whole-filesystem searches; set it to `false` only when
a workflow intentionally needs them.

The `<rules>` section matches upstream pi 1.8.0: tool guidelines plus the two
fixed tail bullets. pir-only bullets (literal paths, broad-search, final
self-check) were removed — their gates live in the tools themselves.
`performance.promptCache` (`auto` default, `off`) controls whether
OpenAI-compatible providers receive cache hints.

`PIR_READ_BEFORE_EDIT` controls the read ledger in both profiles. Unset means
`off` — upstream pi has no such gate — and an explicit value opts in:

| Value | Behavior |
|---|---|
| `off` *(default)* | no check |
| `warn` | proceed with a warning |
| `edit-partial` | partial/stale/never-read edit: warns; `write` strict |
| `edit-warn` | partial and stale reads warn; `write` strict |
| `enforce` | a full, fresh read is required for every edit |

The soft turn budget only injects a transient convergence instruction; it is
never written to the transcript. The hard turn and token budgets terminate an
incomplete run with an identifiable `StopReason::Error`, so a truncated run is
never reported as success. `subagentMaxTurns` / `subagentMaxTotalTokens` bound
every child run and do not replace the per-run budgets — a child stops at
whichever limit is lower.

## Environment overrides

Many keys have a `PIR_*` equivalent that wins over the file — see
[`environment-variables.md`](environment-variables.md).
