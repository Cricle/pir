# CLI reference

`pir` with no subcommand starts the interactive TUI. Everything else is a
subcommand or a global flag. Parsed by clap in
`crates/pir-core/src/coding_agent/cli.rs`; per-command bodies live in
`src/main_cli/`.

```bash
pir                          # interactive TUI agent
pir print "<prompt>"         # non-interactive single run
pir print --mode json "<p>"  # JSONL event stream
pir -p "<prompt>"            # --print shorthand; `-p a -p b` runs a then b
```

## At a glance

| Command | What it is for |
|---|---|
| [`interactive`](#interactive) | The TUI, spelled explicitly |
| [`print`](#print) | One non-interactive run |
| [`task`](#task) | Durable multi-phase objective |
| [`rpc`](#rpc-and-server) | JSON Lines RPC over stdio |
| [`server` / `client`](#rpc-and-server) | Remote session server and its client |
| [`auth`](#auth) | Provider login, logout, status |
| [`models`](#models-and-session) | The resolved model registry |
| [`session` / `sessions`](#models-and-session) | Session storage status and pruning |
| [`jobs`](#jobs) | Detached background jobs |
| [`checkpoint`](#checkpoint) | Per-session file checkpoints |
| [`foreman`](#foreman) | Detached foreman runs and approvals |
| [`mcp`](#mcp) | MCP server management |
| [`install` / `remove` / `list` / `update` / `config`](#packages) | Package management |
| [`grep` / `sed`](#grep-and-sed) | Native grep and sed |
| `version` | Print version information |

## Exit codes

Three values, and they mean different things:

| Code | Meaning |
|---|---|
| `0` | The run finished normally |
| `1` | The request itself failed — a terminal error, a truncated final answer, or a background tool call the host had to give up on |
| `3` | The run completed but its `--check` gate ended UNVERIFIED |

`3` is `pir print` only, and it is checked after `1`: a run that failed outranks
one that merely finished without proving the work, so a failure is never
reported as `3`. When a run exits `3` the answer on stdout is the model's claim,
not a verified result — hence the one-line stderr notice naming what failed.

`--mode json` reports the same codes: the failure/verification verdict is the
process status, while the event stream keeps its in-band abort and error frames
(and the final `agent_end.terminal` answer) for consumers that read the stream
instead of the status.

## Interactive

The TUI, spelled explicitly. Plain `pir` enters the same mode when stdin and
stdout are a TTY; the subcommand exists for callers that cannot rely on that
inference. Requires the `tui` feature.

## Print

Non-interactive run.

- Each positional prompt is its own turn, in order.
- `@file` in a prompt is read as a file reference.
- stdin is read when the prompt is omitted or is `-`.
- `--mode json` switches stdout to the JSONL event stream; the default `text`
  mode leaves the final answer as plain text.

## Task

`pir task <OBJECTIVE>` is a durable multi-phase run:

- Repeat `--phase NAME=INSTRUCTION` for each phase.
- `--budget-turns` / `--budget-tokens` set task-wide budgets.
- Repeat `--check` for the declared verification commands.
- `--task-store` picks the store; `--task-id` resumes a prior task.
- `--json` emits a JSON summary instead of text.

Requires the `durable` and `session` features (both in `full`).

Declared checks run after the final phase, in order and fail-fast. The final
phase's prompt lists them so the model can verify itself, and a failed check gets
one repair turn before it is recorded as failed.

Task turn/token budgets win over the selected performance profile's implicit
caps — a smaller explicit profile cap is still kept.

**Resuming.** A cancelled phase is `PhaseStatus::Cancelled`, not a provider
failure, and the interrupted phase stays owed: killing the process (Ctrl+C,
`SIGTERM`) leaves the record resumable through `--task-id`. An explicit scheduler
`abort()` instead settles `Terminal/Aborted` and keeps its checkpoint as a
read-only record, so a later `--task-id` reports that terminal state rather than
re-running a phase.

A task the crash-loop guard parked (5 restarts without progress by default) does
not advance on its own: `--task-id ID --retry` clears the count and runs it
again.

`--task-id` rejects a new objective and rejects `--check`; transcript identity is
checked before resume. An unlimited remaining budget prints as `unlimited` in
text and `null` in JSON.

TaskHost loads extensions and MCP unless `--no-extensions` / `--no-mcp`, applies
ambient and custom `--skill` / `--prompt-template` resources plus
`--append-system-prompt`, and resolves `--tools` against the final merged
registry. It records an advisory `lane` label in the checkpoint — metadata only,
with no mode-plugin lane. See [durable-spec.md](durable-spec.md).

## RPC and server

`rpc` speaks JSON Lines RPC over stdin/stdout ([remote.md](remote.md#rpc)).

`server` is the remote session server. It requires `PIR_SERVER_AUTH_TOKEN`;
`--unix <path>` binds a Unix socket, and `--allow-unauthenticated` is a
local-development escape hatch only ([remote.md](remote.md#security-model)).

`client` connects to a remote server and prints its session count.

## Auth

With nothing configured, `auth` shows a three-option chooser: subscription login,
environment key, or full status. Otherwise it prints the same per-provider report
as `status`.

Subcommands: `status`, `login <provider>`, `logout <provider>`, `check`,
`print-api-key` ([providers.md](providers.md)).

## Models and session

`models` prints the resolved registry with `list`, or the configured model.

`session` prints session storage status.

`sessions prune` deletes sessions beyond the retention bounds: `--dry-run`,
`--max-age-days`, `--max-sessions`, `--max-bytes`, `--all`, `--json`.

Pruning is deliberately conservative about anything still referenced:

- A transcript referenced by `.task-session-path` is skipped path-scoped
  (relative values resolve against the pointer's own directory) and does not
  consume retention bounds.
- Durable task-store roots (`.task.lock` / `main.jsonl`) are skipped wholesale,
  as are `main.jsonl` / `ids.jsonl` and the task transcripts under them.
- Deleting a transcript removes its `.checkpoints` / `.mode.json` /
  `.checks.json` / `.lane.json` / `.attempts.json` sidecars and the writer lock.
- A session with a live writer lock, or one modified within the last hour
  (the active-write safety window), is never deleted.
- `--dry-run` predicts exactly that: same removals, same `skipped N active`,
  same `freed N bytes` as the real pass would produce right now. Re-run it after
  the safety window if a candidate is still "active".
- `--json` reports genuine failures in `errors` and skipped or junk files in
  `notices`.

## Jobs

`pir jobs` is pir-native — upstream has no `jobs` command. Subcommands: `start`,
`list`, `status`, `wait`, `log`, `reap`, `kill`, `clean`.

Each job lives at `<agent-dir>/jobs/<job-id>/` with a `meta.json` and an
`output.log` capped at 256 MiB, written by a detached supervisor. `start` takes
`--cwd <dir>` and `--shell <path>` (a `-c` shell is required) and needs the
command after `--`.

`wait` exits `0` when the job reached a terminal state and `1` when `--timeout`
elapsed first. The status report stays on stdout either way, so
`pir jobs wait ID && next` only runs after the job actually ended.

## Checkpoint

Per-session file checkpoints: `list`, `restore`.

## Foreman

Detached foreman runs and approvals: `run`, `status`, `logs`, `abort`,
`approve`, `deny`, `resume`, `clean` ([foreman.md](foreman.md)).

## MCP

MCP server management: `add`, `remove`, `check`, `login`, `logout`
([mcp.md](mcp.md)).

## Packages

`install` / `remove` / `uninstall` take a package source — a git URL,
`npm:<name>`, or a local path. `-l` / `--local` writes project settings instead
of user settings ([customization.md](customization.md#packages)).

`list` lists installed packages from user and project settings. `update`
refreshes them: `--models`, `--extensions`, `--all`, `--self`, `--force`.

`config` is the package and resource listing (`--json`), with
`--enable` / `--disable KIND:PATTERN` and `--source`.

## Grep and sed

Native `grep` and `sed`. Unsupported syntax execs the system tool with the
original argv; `--no-fallback` or `PIR_NATIVE_FALLBACK=0` disables that
fallback.

## Global flags

Accepted by every subcommand (`global = true`).

### Session selection

| Flag | Effect |
|---|---|
| `-c`, `--continue` | Continue the most recent session |
| `-r`, `--resume` | Resume picker |
| `--session <id\|path>` | Open a specific session |
| `--session-id <uuid>` | Open an exact id |
| `--fork <id\|path>` | Fork a session |
| `--no-session` | Ephemeral: nothing persisted |
| `--session-dir <dir>` | Override the session root |
| `--name <NAME>` | Session name |
| `--no-context-files` | Skip AGENTS.md / CLAUDE.md |

### Model and prompt

| Flag | Effect |
|---|---|
| `--provider <NAME>` / `--model <PATTERN>` | Select the provider / model |
| `--models <pattern>` | Model scope (settings `enabledModels`) |
| `--list-models [search]` | List the resolved registry, optionally fuzzy-filtered |
| `--api-key <key>` | Explicit credential |
| `--thinking <LEVEL>` | Thinking level |
| `--system-prompt <TEXT>` / `--append-system-prompt <TEXT>` | Override / append the prompt |
| `--perf-profile <name>` | `balanced` (default) or `efficient` ([settings.md](settings.md#performance-profiles)) |
| `--check <CMD>` | A verification command the run must actually execute — exit 0, after the last edit — before it may report done. Repeatable and matched verbatim. Persisted with an ordinary session. For `pir task`, checks live in the durable checkpoint and `--check` cannot be combined with `--task-id` ([foreman.md](foreman.md#verification-floor---check)) |

### Tools and extensions

| Flag | Effect |
|---|---|
| `--tools <TOOLS>` / `--exclude-tools <TOOLS>` | Explicit tool selection / exclusion |
| `--no-tools` / `--no-builtin-tools` | Drop all tools / only the builtin ones |
| `-e`, `--extension <PATH>` | Load a JS/TS extension (repeatable) |
| `--no-extensions` (alias `--ne`) | Skip discovery |
| `--only-builtin` | Load exactly the Rust builtins (no settings/package scan, no QuickJS/SWC) |
| `--no-mcp` | Skip MCP servers |
| `--help-extensions` | Load extensions and list the flags they registered |

With no selection flag the run declares upstream pi's four tools — `read`,
`bash`, `edit`, `write` — and loads no builtin extension. Everything else is
opt-in: `-e builtin:<name>` loads one builtin (for example `-e builtin:todo` or
`-e builtin:mode`), `--tools <name>` selects a tool and pulls in the builtin
that registers it (`--tools todo`), and `--exclude-tools` subtracts from the
default four.

`--help` never executes extension code; only `--help-extensions` loads them.

### Resources

| Flag | Effect |
|---|---|
| `--skill <PATH>` / `--no-skills` | Skill paths / disable discovery ([customization.md](customization.md#skills)) |
| `--prompt-template <PATH>` / `--no-prompt-templates` | Prompt templates ([customization.md](customization.md#prompt-templates)) |
| `--theme <PATH>` / `--use-theme <NAME>` / `--no-themes` | Themes ([tui.md](tui.md#themes)) |
| `--mode <MODE>` | Run/output host: `text` (default print), `json` (JSONL event stream), or `rpc` |
| `--tui-mode <MODE>` | TUI layout mode |

`--mode` selects a host, not an agent mode. Foreman, plan and normal are TUI
`/mode` commands, not values for this flag.

### Trust, output and misc

| Flag | Effect |
|---|---|
| `-a`, `--approve` | Trust project-local files for this run |
| `-na`, `--no-approve` | Ignore project-local files for this run |
| `--export <...>` | Render the session to HTML |
| `--offline` | Disable startup network operations (same as `PI_OFFLINE=1`) |
| `--verbose` | Verbose logging |

## `pir image`

Generate an image from a prompt, or discover the catalog's image models. The
credential chain is the normal one (`auth.json`, then the provider's environment
variable); nothing is read from an agent directory beyond that.

```text
pir image models
pir image generate --prompt "a koi pond" --out koi.png
pir image generate --prompt "a koi pond" --model google/imagen-4.0-generate-001
```

| Argument | Effect |
|---|---|
| `--prompt <TEXT>` | What to draw (required for `generate`) |
| `-o`, `--out <PATH>` | Output file. Omitted: `image-<unix-millis>.<ext>`, where the extension follows the returned MIME type. With `--n > 1` the path becomes a stem (`out-1.png`, `out-2.png`) |
| `--model <provider/id>` | Catalog image model; overrides `PIR_IMAGE_MODEL` |
| `--size <WxH>` | Pixel size; providers that only take an aspect ratio translate it |
| `--n <COUNT>` | How many images; each is written as its own file |
| `--quality` / `--background` / `--negative` / `--seed` | Provider knobs, forwarded where the API supports them |
| `--dry-run` | Print the resolved provider, model, base URL and parameters, then exit **without sending a request** (offline check of a configuration) |

Progress goes to stderr; the written path, byte count and MIME type go to
stdout, one line per image. `pir image models` lists every catalog image model
with `key: yes` / `key: no`, which is the fastest way to see why a run would
fail before it starts.

## See also

- [`settings.md`](settings.md) — the settings.json surface behind these flags
- [`environment-variables.md`](environment-variables.md) — every `PI_*`/`PIR_*` var
- [`remote.md`](remote.md#security-model) — server auth, trust, and remote-execution defaults
