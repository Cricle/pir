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
| `tools` | Per-tool execution settings. `commandTimeoutMs` (default 120000; `0` restores upstream's no-default timeout), `broadSearchGuard` (default true) |
| `defaultTools` | Default tool selection (same as `--tools`) |
| `performance` | `profile: "balanced" \| "efficient"` and its overrides ([settings.md](#performance-profiles)) |
| `npmCommand` | argv form used for npm lookup/install |
| `doubleEscapeAction` | What a double Escape does |

## Session and storage

| Key | Purpose |
|---|---|
| `sessionDir` | Session root override |
| `sessionRetention` | `maxAgeDays` / `maxSessions` / `maxBytes` (drives `pir sessions prune`) |
| `compaction` | Auto-compaction thresholds |
| `branchSummary` | Branch-summarization behavior |
| `queueMode`, `steeringMode`, `followUpMode` | Input queueing (`one-at-a-time` vs `all`) |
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
| `transport` | Provider transport tuning |
| `retry` | Retry policy (`maxRetries`, delay caps, `timeoutMs`) |
| `httpProxy`, `httpIdleTimeoutMs` | HTTP proxy and idle timeout |
| `websocketConnectTimeoutMs`, `websockets`, `cacheWarming` | WebSocket and cache-warming controls |
| `sessionShareDestination` | Where shared sessions go |

## Terminal and TUI

| Key | Purpose |
|---|---|
| `theme` | Theme name or path |
| `tuiMode` | Fullscreen vs inline |
| `fullscreenExitOutput`, `fullscreenScrollbar`, `fullscreenCopyOnSelect`, `fullscreenWheelScrollLines` | Fullscreen behavior |
| `keybindings` | Keybinding overrides ([tui.md](tui.md#keybindings)) |
| `terminal` | Terminal capability overrides |
| `images` | Inline-image limits and resize |
| `markdown` | Markdown rendering options |
| `editorPaddingX`, `outputPad`, `autocompleteMaxVisible`, `showHardwareCursor` | Editor/layout |
| `externalEditor`, `shellPath`, `shellCommandPrefix`, `shellPool` | Shell and editor integration |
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

`PIR_READ_BEFORE_EDIT` controls the read gate in both profiles:

| Value | Behavior |
|---|---|
| `off` | no check |
| `warn` | proceed with a warning |
| `edit-partial` *(default)* | partial/stale/never-read edit: warns; `write` strict |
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
