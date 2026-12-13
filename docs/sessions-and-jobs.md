# Sessions, checkpoints, jobs, and durable tasks

pir keeps four kinds of long-lived state apart: the **session transcript**, the
**file checkpoint** ledger, **background jobs**, and **durable tasks**. Each has
its own storage and its own recovery rules.

## Sessions

A session is a JSONL transcript under
`<agent-dir>/sessions/<encoded-cwd>/`, byte-compatible with upstream pi.
`PIR_SESSION_DIR` overrides the root; settings `sessionDir` and `--session-dir`
also participate.

```bash
pir                         # new interactive session
pir -c                      # continue the most recent session
pir -r                      # resume picker
pir --session <id|path>     # open a specific session
pir --session-id <uuid>     # exact id
pir --fork <id|path>        # fork at the current leaf
pir --no-session            # ephemeral; nothing is written
pir --no-context-files      # skip AGENTS.md / CLAUDE.md discovery
```

Interactive mode loads `AGENTS.override.md` / `AGENTS.md` / `CLAUDE.md` and
supports `/model`, `/thinking`, `/compact`, `/sessions`, `/help`, plus commands
registered by extensions. A session's header records its cwd, model, and
protocol version (8); a mismatch is rejected rather than silently migrated.

Session selection flags are resolved once at startup. `--no-session` is refused
by `pir task`, which needs a durable store.

### Retention

```bash
pir sessions prune [--dry-run] [--all] [--json] \
  [--max-age-days D] [--max-sessions N] [--max-bytes B]
```

Prune deletes sessions beyond the configured bounds. Defaults are opt-in:
nothing is deleted until `sessionRetention` is configured (or flags are given);
when explicitly run, the defaults are 30 days / 500 sessions / 2 GiB. A durable
task's transcript is exempt while `.task-session-path` references it.

## File checkpoints

`edit` and `write` snapshot the target before changing it. The checkpoint ledger
lets you inspect and restore those snapshots:

```bash
pir checkpoint list [--session <path>] [--limit N] [--json]
pir checkpoint restore <id|latest> [--session <path>] --root <dir> \
  [--dry-run] [--json]
```

`--root` confines every restored path and is required for both dry runs and real
restores; the session header's cwd is never used as a security root. `latest`
resolves to the newest checkpoint in the session.

## Background jobs

`pir jobs` runs detached commands that survive the agent exiting and are tracked
across processes (pir-native; upstream `pi` has no `jobs` command):

```bash
pir jobs start -- <command...>   # detached run, prints the job id
pir jobs list                    # newest first (--json)
pir jobs status <id>             # persisted status (--json)
pir jobs wait <id> [--timeout S] # wait for a terminal state (default 600s)
pir jobs log <id> [--lines N]    # output tail (defaults 4096 lines / 262144 bytes)
pir jobs reap <id>               # status + output, mark reaped (--json)
pir jobs kill <id>               # kill the supervisor process tree
pir jobs clean [--older-than-days D | --all]  # prune job dirs (default 7 days, --json)
```

Each job is `<agent-dir>/jobs/<job-id>/` with `meta.json` and an `output.log`
capped at 256 MiB, written by a detached supervisor. `start` takes `--cwd <dir>`
and `--shell <path>` (a `-c` shell is required) and must receive the command
after `--`. A job's terminal state is the **shell's** exit: a background process
the command started (e.g. `(sleep 3600; …) & exit 0`) does not keep the job
`running` — the supervisor drains output for a bounded quiet window (0.5 s, at
most 5 s while output keeps arriving) and then records the exit.

## Durable tasks

`pir task` runs a multi-phase objective with a single budget and a durable
record that survives restarts. It is the non-interactive form of a long task;
foreman and the TUI lanes are documented in [`foreman.md`](foreman.md).

```bash
pir task "<objective>" \
  --phase plan="Write a plan" \
  --phase build="Implement it" \
  --phase check="Run the checks" \
  --budget-turns 40 --budget-tokens 200000 \
  --check "cargo test" \
  --json
```

| Flag | Meaning |
|---|---|
| `--phase NAME=INSTRUCTION` | ordered phase (repeatable) |
| `--budget-turns N` | maximum total agent turns across phases |
| `--budget-tokens N` | maximum total tokens across phases (`0` disables the cap) |
| `--check <command>` | declared check run before the task can settle (repeatable) |
| `--task-store <dir>` | durable store directory (default `<session-dir>/tasks`) |
| `--task-id <id>` | resume an existing task |
| `--retry` | with `--task-id`, clear a restart-limit park and run again |
| `--json` | emit one machine-readable summary |

A task record carries one objective, its ordered phases, one budget, and a
phase cursor. The budget spans phases: a resumed task resumes on the debited
budget rather than restarting it. A task that crashes mid-phase resumes at the
last committed step; a task that exhausts its budget parks with a stated reason
instead of silently succeeding. `--check` commands are capped and validated
before the store is created, and the check repair turn draws from the same task
budget.

The engine-side contract — records, storage, transactions, effect sandwich,
terminal states, crash-loop guard — is in [`durable-spec.md`](durable-spec.md).

## See also

- [`cli.md`](cli.md) — every flag and exit code.
- [`foreman.md`](foreman.md) — lane sizing and delegation.
- [`durable-spec.md`](durable-spec.md) — the durable kernel.
- [`settings.md`](settings.md) — `sessionRetention`, `sessionDir`.
