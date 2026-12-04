# CLI reference

`pir` with no subcommand starts the interactive TUI. Anything else is a
subcommand or a global flag. Parsed by clap in
`crates/pir-core/src/coding_agent/cli.rs`; per-command bodies live in
`src/main_cli/`.

```bash
pir                          # interactive TUI agent
pir print "<prompt>"         # non-interactive single run
pir print --mode json "<p>"  # JSONL event stream
pir -p "<prompt>"            # --print shorthand; `-p a -p b` runs a then b
```

## Subcommands

| Command | Purpose |
|---|---|
| `interactive` | The interactive TUI agent, spelled explicitly. `pir` with no subcommand enters the same mode when stdin/stdout is a TTY; the subcommand exists for callers that cannot rely on that inference. Requires the `tui` feature |
| `print` | Non-interactive run. Positional prompts each run as their own turn; `@file` is read as a file reference; stdin is read when the prompt is omitted or `-`. `--mode json` switches to the JSONL event stream. |
| `task` | Durable multi-phase task: `pir task <OBJECTIVE>`, repeat `--phase NAME=INSTRUCTION`, set task-wide `--budget-turns`/`--budget-tokens`, repeat `--check`, select `--task-store`, resume with `--task-id`, and emit a JSON summary with `--json`. Requires `durable` and `session` (included in `full`). Declared checks run after the final phase, in order and fail-fast, and the final phase's prompt lists them so the model can verify itself; a failed check gets one repair turn before it is recorded as failed. Task turn/token budgets win over the selected performance profile's implicit caps (a smaller explicit profile cap is kept). A cancelled phase is `PhaseStatus::Cancelled`, not a provider failure, and the interrupted phase stays owed: killing the process (Ctrl+C, `SIGTERM`) leaves the record resumable through `--task-id`, while an explicit scheduler `abort()` settles `Terminal/Aborted` and keeps its checkpoint as a read-only record (a later `--task-id` reports that terminal state instead of re-running a phase). An unlimited remaining budget is printed as `unlimited` in text and `null` in JSON. TaskHost loads extensions/MCP unless `--no-extensions`/`--no-mcp`, applies ambient and custom `--skill`/`--prompt-template` resources plus `--append-system-prompt`, and resolves `--tools` against the final merged registry. It records an advisory `lane` label in the checkpoint (metadata only; no mode-plugin lane, D1, or D4). `--task-id` rejects a new objective and `--check`; transcript identity is checked before resume. A task the crash-loop guard parked (5 restarts without progress by default) does not advance on its own: `--task-id ID --retry` clears the count and runs it again. See [durable-spec.md](durable-spec.md). |
| `rpc` | JSON Lines RPC over stdin/stdout ([rpc.md](rpc.md)) |
| `server` | Remote session server. Requires `PIR_SERVER_AUTH_TOKEN`; `--unix <path>` binds a Unix socket; `--allow-unauthenticated` is a local-dev escape hatch only ([security.md](security.md)) |
| `client` | Connect to a remote server and print its session count |
| `auth` | With nothing configured: a 3-option chooser (subscription login, environment key, full status). Otherwise the same per-provider report `status` prints. Subcommands: `status`, `login <provider>`, `logout <provider>`, `check`, `print-api-key` ([providers.md](providers.md)) |
| `models` | `list` (the registry) or print the configured model |
| `session` | Print session storage status |
| `sessions` | `prune` — delete sessions beyond the retention bounds (`--dry-run`, `--max-age-days`, `--max-sessions`, `--max-bytes`, `--all`, `--json`). A transcript referenced by `.task-session-path` (relative values resolve against the pointer's own directory) is skipped path-scoped and does not consume retention bounds; durable task-store roots (`.task.lock`/`main.jsonl`) are skipped wholesale, as are `main.jsonl`/`ids.jsonl` and task transcripts under them. Deleting a transcript removes its `.checkpoints`/`.mode.json`/`.checks.json`/`.lane.json`/`.attempts.json` sidecars and the writer lock. `--json` reports genuine failures in `errors` and skipped/junk files in `notices` |
| `jobs` | Detached background jobs: `start`, `list`, `status`, `wait`, `log`, `reap`, `kill`, `clean` |
| `checkpoint` | Per-session file checkpoints: `list`, `restore`, `run` |
| `foreman` | Detached foreman runs and approvals: `run`, `status`, `logs`, `abort`, `approve`, `deny`, `resume`, `clean` ([foreman.md](foreman.md)) |
| `mcp` | MCP server management: `add`, `remove`, `check`, `login`, `logout` ([mcp.md](mcp.md)) |
| `install` / `remove` / `uninstall` | Package sources (git URL, `npm:<name>`, local path); `-l`/`--local` writes project settings ([packages.md](packages.md)) |
| `update` | Refresh packages: `--models`, `--extensions`, `--all`, `--self`, `--force` |
| `list` | List installed packages from user and project settings |
| `config` | Package/resource listing (`--json`), `--enable`/`--disable KIND:PATTERN`, `--source` |
| `grep` / `sed` | Native grep/sed; unsupported syntax execs the system tool with the original argv (`--no-fallback`/`PIR_NATIVE_FALLBACK=0` disables) |
| `version` | Print version information |

`pir jobs` is pir-native (upstream has no `jobs` command). Each job lives at
`<agent-dir>/jobs/<job-id>/` with `meta.json` and an `output.log` capped at
256 MiB, written by a detached supervisor. `start` takes `--cwd <dir>` and
`--shell <path>` (a `-c` shell is required) and needs the command after `--`.
`wait` exits 0 when the job reached a terminal state and 1 when `--timeout`
elapsed first; the status report stays on stdout either way, so
`pir jobs wait ID && next` only runs after the job actually ended.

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
| `--system-prompt <TEXT>` / `--append-system-prompt <TEXT>` | Override/append the prompt |
| `--perf-profile <name>` | `balanced` (default) or `efficient` ([performance-profiles.md](performance-profiles.md)) |
| `--check <CMD>` | A verification command the run must actually execute (exit 0, after the last edit) before it may report done. Repeatable; matched verbatim. Persisted with an ordinary session. For `pir task`, checks live in the durable checkpoint and `--check` cannot be combined with `--task-id`. See [verification-floor.md](verification-floor.md) |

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

### Resources

| Flag | Effect |
|---|---|
| `--skill <PATH>` / `--no-skills` | Skill paths / disable discovery ([skills.md](skills.md)) |
| `--prompt-template <PATH>` / `--no-prompt-templates` | Prompt templates ([prompt-templates.md](prompt-templates.md)) |
| `--theme <PATH>` / `--use-theme <NAME>` / `--no-themes` | Themes ([themes.md](themes.md)) |
| `--mode <MODE>` | Run/output host: `text` (default print), `json` (JSONL event stream), or `rpc`. Foreman/plan/normal are TUI `/mode` commands, not flag values |
| `--tui-mode <MODE>` | TUI layout mode |

### Trust, output and misc

| Flag | Effect |
|---|---|
| `-a`, `--approve` | Trust project-local files for this run |
| `-na`, `--no-approve` | Ignore project-local files for this run |
| `--export <...>` | Render the session to HTML |
| `--offline` | Disable startup network operations (same as `PI_OFFLINE=1`) |
| `--verbose` | Verbose logging |

`--help` never executes extension code; only `--help-extensions` loads them.

## See also

- [`settings.md`](settings.md) — the settings.json surface behind these flags
- [`environment-variables.md`](environment-variables.md) — every `PI_*`/`PIR_*` var
- [`security.md`](security.md) — server auth, trust, and remote-execution defaults
