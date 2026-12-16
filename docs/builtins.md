# Builtins

pir compiles native Rust ports of the upstream extension packages behind cargo
features. Each builtin registers the same tool/command surface as the package it
replaces, so an installed JS package can be swapped for the native one without
changing prompts or settings.

| Builtin | Feature | Default | Registers |
|---|---|---|---|
| `subagent` | `subagent` | on | the `subagent` tool |
| `mode` | `mode` | on | `/mode`, `/check`, `/approvals`, lane selection, the mode panel — the mode **host** |
| `foreman` | `foreman` | on | the `foreman` mode definition, `/foreman`, `ctrl+shift+m`, `pir foreman` |
| `plan` | `plan` | on | the `plan` mode definition, `submit_plan`, `plan_step`, `/plan`, `alt+m`, `ctrl+shift+n` |
| `mcp` | `mcp` | off | MCP clients and the `mcp` tool |
| `codemode` | `extensions` | off | the `codemode` sandbox tool |
| `context-mode` | `context-mode` | off | twelve `ctx_*` tools, two hooks |
| `tool-search` | `tool-search` | off | `tool_search` |
| `tool-repair` | `tool-repair` | off | no tool; repairs assistant messages and requests |
| `todo` | `todo` | on | `todo` tool, `/todos`, dock widget |
| `memory` | `memory` | off | `memory` tool, `/memory`, auto-recall |
| `phone` | `phone` | off | phone relay client |

The mode family is three builtins on purpose. `mode` owns the singular state —
the active mode, the approval queue, the journal, the execution contract, the
`mode`/`mode_phase` status cells, the band and the panel — and `foreman` and
`plan` are ordinary plugins that each contribute a *mode definition*: a label, a
read-only allowlist, a prompt section, an initial phase. No engine code names
either label, so a third-party native plugin registers its own mode with
`ctx.register_mode(…)` and reaches it through `/mode <label>`. The `mode`
feature pulls in both plugins; disabling `plan` leaves `/mode plan` reporting an
unknown mode while `/mode foreman` keeps working, and vice versa.

Enable/disable with `--only-builtin` (load no JS extensions), `--no-extensions`
(load no JS extensions or builtins), or the settings key
`disabledBuiltinExtensions: ["todo", …]`. The default plan is the `on` rows;
`mcp` joins on its own once `mcp.json` defines a server, and an `off` builtin
joins when named — `-e builtin:<name>`, or `--tools <tool>` / `defaultTools`
for the builtin owning that tool. A trimmed build reports a not-compiled
diagnostic instead of silently missing the name. Builtins are `replaceable`: a
user extension registering the same tool or command omits the builtin.

## `todo`

A transcript-backed task list. One tool, `todo`, with `create`, `update`,
`batch`, `list`, `get`, `delete`, `clear`. `batch` applies an ordered array of
`create`/`update`/`delete`/`clear` operations atomically (max 100), so a model
can finish one task and start the next in a single request. `delete` tombstones
a task so historic `blockedBy` edges still resolve; `clear` resets the id
counter. Status transitions: `pending` ↔ `in_progress` → `completed` → `deleted`.

State is persisted in the transcript itself: every call embeds the complete
post-mutation snapshot in `details`, and replay takes the last matching `todo`
result. Compaction keeps the newest surviving snapshot; a cut that drops every
result resets to empty. The interactive `/todos` overlay supports
select/expand/advance/delete, and a dock widget shows a clipped summary
(`ctrl+shift+t` toggles one-line counts). Limits: 1,000 tasks per session,
16 KiB metadata per task, 100 batch items.

Settings: none beyond `disabledBuiltinExtensions`. Full semantics and the
upstream deviation table: [`archive/superseded/todo-builtin.md`](archive/superseded/todo-builtin.md).

## `memory`

Embeds the cm-memory engine (`cm-memory` crate) as native Rust; no external `cm`
process is spawned. One tool, `memory`, whose `action` names follow the `cm` CLI
— `init`, `append`, `remember`, `recall`, `context`, `search`, `brief`, `pack`,
`get`, `scan`, `status`, `frame`, `claim`, `release`, `finish`, `feedback`,
`govern`, `audit`, `conflicts`, `similar`, `merge`, `forget`, `purge`, `explore`,
`wiki`, `absorb`, `checkpoint`, `reindex`, `verify`, `doctor`, `import`,
`export`, `skill`, `version`, `help`. `/memory` accepts the same flags as the
`cm` CLI.

Store policy (`settings.memory.store`):

| Value | Path |
|---|---|
| `session` (default) | `<session-dir>/cm`, shared by all sessions in the same cwd |
| `workspace` | `<project-root>/cm` (team-shared; readable by the `cm` CLI) |
| `agentDir` | `<agent-dir>/memory/<fnv1a64(project-root)>/cm` (personal) |
| `path` | the explicit `memory.path` file |

Auto-recall (`memory.autoRecall`, default on): questions and long prompts get a
`cm brief` (default 600 tokens / 3 items); short edit prompts get nothing; short
continuation prompts get only the active task frame. The injected block is
XML-escaped and marked untrusted. `memory.autoBrief` (default off) injects a
stable frame brief into the system prompt. Writes are explicit: nothing is
auto-written except a checkpoint after writes (`checkpointOnSettle`).

## `context-mode`

Think-in-code execution plus an FTS5 knowledge base. The model writes JavaScript
or TypeScript that runs in the embedded QuickJS sandbox; only stdout enters the
transcript. Twelve tools: `ctx_execute_tool`, `ctx_execute`, `ctx_execute_file`,
`ctx_batch_execute`, `ctx_batch`, `ctx_index`, `ctx_search`, `ctx_resume`,
`ctx_fetch_and_index`, `ctx_stats`, `ctx_purge`, `ctx_doctor`.

Two hooks, both default on:

- `tool_call` blocks `curl`/`wget`/`Invoke-WebRequest`, and simple single-file
  `cat`/`head`/`tail`/`read` of a non-image file over 64 KiB, with guidance to
  `ctx_fetch_and_index` / `ctx_execute_file`.
- `tool_result` indexes a finalized text result over 20 KiB under the session
  source, so `ctx_search` can recall it.

Retention is per session: 2,000 journal rows / 32 MiB / 7 days, 4,000 chunks /
64 MiB, and a project-wide fetch cache of 256 rows / 64 MiB. `ctx_stats` and
`ctx_doctor` report the limits and the current session's usage. Disable routing
with `PIR_CONTEXT_MODE_ROUTING=0`; disable auto-indexing with
`PIR_CONTEXT_MODE_INDEX_RESULTS=0`.

## `tool-search`

BM25 discovery over tools that are callable but not yet active (`codemode` and
`deferred` exposure). One tool, `tool_search`, with `query` and an optional
`limit` (default 8). Matches are written into the session's active set, so they
are callable on the next request of the same run. No matches is a success with
an empty `loaded` list, not an error. The tool is never default-active: name it
(`--tools tool_search` / `defaultTools`), or let the MCP `deferred` reach layer
activate it.

## `tool-repair`

Registers no tool, command, or flag. It repairs malformed assistant tool calls
before they are persisted and resent:

1. GLM token-leak strip.
2. Anchor-bleed strip.
3. Grammar-leak recovery/strip.
4. Live-schema repair against the real tool schemas (rename aliases, coerce
   numeric strings, drop unknown properties).
5. Phantom `toolUse` normalization.

A `before_provider_request` handler also strips anchor-bleed text from request
payloads for the models listed in `anchorBleedModels`. Unrepairable calls keep
their original error. Debug logging: `PI_TOOL_REPAIR_DEBUG` (one stderr line per
repair). Config: `<agent-dir>/extensions/pi-tool-repair.json`.

## `subagent`, `mode`, `mcp`, `codemode`, `phone`

- **`subagent`** — the `subagent` tool for single/chain/parallel child sessions.
  It is the delegation seam foreman and plan mode use. See
  [`foreman.md`](foreman.md).

  A child runs in the background by default in the interactive TUI: the call
  answers with a placeholder and the real result arrives as a follow-up message
  once the run settles, so the parent's turn keeps moving. Pass
  `"background": false` when the same turn needs the child's conclusion. A host
  that cannot detach (print, a borrowed-hook host) runs the child in the
  foreground instead of failing. `ctrl+shift+s` switches the transcript to one
  run's full conversation; `ctrl+o` expands a run's body in the parent
  transcript.

  The two agents also have a message channel of their own: `send_to_agent`
  (parent) steers a running child, and the child's `send_to_parent` reports
  back mid-run. Both queue on the receiver's OWN session — `steer` lands before
  its next model request, `followUp` once it would otherwise stop — so a
  message is real input, not a tool-side echo. Each exchange is recorded on the
  run board and rendered as a coordination thread in the subagent view. An
  agent whose `tools:` frontmatter narrows the set must list `send_to_parent`
  itself: the allowlist is the hard capability gate and is never widened
  implicitly.
- **`mode`** — the mode *host*: `/mode <label>|normal|auto`, `/approvals`,
  first-prompt lane sizing, the `MODE:`/`PHASE:` status cells, the activity band
  and the panel. It defines no mode of its own. The band reads
  `Foreman · delegating · …` (what the mode is doing now), not a second copy of
  the footer's `MODE:`/`PHASE:` cells. See [`foreman.md`](foreman.md).
- **`foreman`** — the router mode as a plugin: a `ModeDefinition` with the
  delegation contract, `/foreman` for its routing settings, `ctrl+shift+m` for
  the panel. See [`foreman.md`](foreman.md).
- **`plan`** — the investigation mode as a plugin: a read-only `ModeDefinition`,
  the `submit_plan` exit tool, the `plan_step` progress tool (armed only under an
  approved plan), `/plan status|panel|approve|deny|clear`, `alt+m` to toggle the
  mode and `ctrl+shift+n` for the panel, and the `<session>.plan.json` plan of
  record. This native mode **replaces the third-party `pi-plan` package**:
  `pi-plan`'s `[DONE:n]` markers are not understood — a plan's steps are `tasks`
  in the sidecar. See [`foreman.md`](foreman.md#plan-of-record).
- **`mcp`** — MCP server clients and tool exposure. See [`mcp.md`](mcp.md).
- **`codemode`** — a sandboxed QuickJS script whose only bridge is
  `await executeTool(name, params)`. It runs in a worker process by default
  (`PIR_CODEMODE_WORKER=0` uses a thread); limits are
  `PIR_CODEMODE_TIMEOUT_MS`, `PIR_CODEMODE_MAX_OUTPUT_CHARS`,
  `PIR_CODEMODE_MAX_OUTPUT_ITEMS`, and `codemode.sandboxMemoryMb` (default
  128 MiB). See [`extensions.md`](extensions.md).
- **`phone`** — the native client for the central relay. See
  [`remote.md`](remote.md#phone-relay).

## See also

- [`settings.md`](settings.md) — `disabledBuiltinExtensions`, `memory`,
  `codemode`, `extensionLimits`.
- [`extensions.md`](extensions.md) — writing your own extension or replacing a
  builtin.
- [`archive/superseded/`](archive/superseded/) — the full internal specs and
  upstream deviation tables.
