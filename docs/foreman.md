# Foreman mode

`/mode foreman` runs a **read-only main session** that delegates implementation
to workers through `subagent`, gates each result through an independent
reviewer, and settles with a bounded rework loop. Three settings add durability,
approvals, isolation and detached runs on top of that default.

Implementation: `crates/pir-builtin-mode/` (`mode.rs`, `delegation.rs`,
`settings.rs`, `approvals.rs`, `journal.rs`); detached CLI:
`src/main_cli/foreman_mode.rs`.

## Commands

```text
/mode foreman | normal | plan | auto
/foreman [worktree on|off] [router inline|process] [approvals auto|manual]
/approvals

pir foreman run "<task>" [--foreground] [--worktree] [--router ...] [--approvals ...]
pir foreman status|logs|abort|approve|deny|resume|clean ...
```

Defaults: `approvals=auto`, `router=inline`, `worktree=off`. With those the
behavior is identical to the original foreman layer.

## Automatic lane selection

A session that never types `/mode` is sized on its first prompt and routed:

| size | lane | guarantee |
|---|---|---|
| small (one deliverable, no sequence) | `normal` | `--check` verification floor |
| medium (several deliverables, or a sequence) | `normal` | same mode-plugin floor when a planned-check sidecar is available to the regular session; `pir task` enforces its `CheckSpec`s directly instead of selecting a mode lane |
| large (many deliverables, a long sequence, or a retry) | `foreman` | independent reviewer |

Sizing is `size_task` in `crates/pir-builtin-mode/src/size.rs` — a pure function
of the prompt, pinned to recorded task fixtures rather than a model's
self-assessment. The lane and its reason are shown once and written to
`<session>.lane.json`.

Three rules keep the routing from surprising anyone:

- **Selection happens once**, on the first user prompt. A lane is a property of
  the task, so a long conversation cannot flip guarantees mid-flight.
- **A user-typed `/mode` outranks the sizer**, permanently. `/mode auto` hands
  the decision back.
- **A large task never enters a lane that needs a human.** `manual` approvals,
  an inactive `subagent` tool, and the one-shot `pir print` host all demote it
  to `normal` with a stated reason: a headless run has nobody to decide an
  approval or answer a reviewer gate. `pir print` reports
  `ExtensionMode::Print`, so it stays in `normal` no matter how large the
  prompt is, and the `--check` floor still applies. The test is that mode, not
  "has a UI": the SDK's `Headless` default is *not* demoted, because an
  embedded session can act on a worker transcript itself.

Leaving a chosen `foreman` lane mid-run is refused with the recorded reason:
that lane's guarantee is the independent reviewer, and dropping it before the
work is verified is the one thing the routing promised not to do. The escape
hatches are `/mode normal --force`, or waiting for the run to finish.

### What a lane declares

A small or medium lane advertises only the tools it is likely to need
(`read`,`bash`,`edit`,`write`,`tool_search`, plus `grep`/`find`/`ls` for
medium). Every other tool stays **active and callable** — only the
declaration narrows — so `tool_search` still reaches what was not advertised,
and a tool you installed yourself is never hidden by a heuristic.

This is why the lane outranks `--perf-profile efficient`. That profile narrows
the *active* set to `read/bash/edit/write`, which would leave a foreman session
with no `subagent` and nothing to delegate through; the mode now states its
required tools and they are unioned back. An explicit `--tools` still wins, and
foreman is refused outright when your selection leaves no `subagent` — a
foreman that cannot delegate is not a weaker mode, it is a broken one.

## Settings

`ModeSettings` (`settings.rs`), persisted per session:

| Setting | Values | Default | Effect |
|---|---|---|---|
| `approvals` | `auto` \| `manual` | `auto` | `manual` blocks each worker delegation until a user decision |
| `router` | `inline` \| `process` | `inline` | `process` runs one `pir --mode json --no-session` child per task |
| `worktree` | `on` \| `off` | `off` | Each worker runs in an isolated git worktree |

The active settings are rendered into a `<foreman_settings>` block in the
system prompt. Only static text is inserted — user input never reaches the
prompt.

## Tool surface

`MODE_ALLOWED_TOOLS` (`delegation.rs`) — the direct tools a foreman or plan
session may call:

```text
submit_plan, subagent, read, grep, find, ls, tool_search, todo,
bg_status, bg_abort
```

`submit_plan` is visible only in plan mode. Everything else is blocked, so the
main session cannot edit files itself. Child tool sets are narrower:

| Child | Tools |
|---|---|
| plan-mode subagent | `read`, `grep`, `find`, `ls` |
| reviewer | `read`, `grep`, `find`, `ls`, `bash` |

The reviewer keeps `bash` because its contract requires a smoke check, but
loses every write-capable tool.

## Durable journal

Per-session sidecar `<session>.foreman.jsonl` (`journal.rs`): append-only JSONL,
rewritten as one snapshot above 256 KiB or at shutdown. It restores mode
settings, phase, worker generation, reviewer call id, nudge count, pending
approvals and the next-worker approval flag. No SQLite dependency — JSONL plus
`fsync` and atomic rename cover the durability requirement.

Call ids are stored as stable FNV-1a hashes rather than raw ids, so a long
session's journal stays small and survives Rust upgrades.

Journal version `1`; approval history is capped at 64 records.

## Approvals

`approvals.rs`. With `approvals=manual` a worker delegation is blocked with a
stable reason and a pending request is recorded. The decision arrives via
`/approvals` (TUI) or `pir foreman approve <id>` (detached run), and the foreman
resumes.

- Approving task A never admits task B — each approval is bound to its id.
- A denied task can be requested again; its id reopens as a fresh request
  instead of being deduped away.
- A denied call creates no worker generation.
- Reviewer PASS is persisted per worker generation, so a resumed session does
  not re-gate an already verified worker.
- `/mode normal --force` is the emergency exit while a run is busy.

`ApprovalKind` is `worker` (the default, so older journals replay unchanged) or
`plan`. A plan approval carries a `Verification` clause: one or more concrete
shell commands that must be executed and succeed. Free-form prose is
deliberately not representable — it cannot be checked, so a model's claim could
stand in for evidence.

## Worktree isolation

Enabled with `worktree on` or per-call `isolation: "worktree"` on a `subagent`
task.

- Worktrees are created only for clean repositories.
- Successful runs merge back into the main workspace; `worktreeMerge` controls
  how.
- A conflict **or a failed run** retains the worktree so the foreman can inspect
  the worker's partial changes.
- Reviewer calls run against the merged workspace. A FAIL is fix-forward, not an
  automatic rollback.

## Process executor

`router=process`, or `executor: "process"` on a `subagent` task, runs each task
as a child `pir --mode json --no-session` process
(`crates/pir-core/src/plugins/subagent/process.rs`). It parses the JSON event
stream and enforces the same turn/wall-clock/abort budgets as the inline path.

- The parent's provider-scoped credential is inherited through
  `PIR_SUBAGENT_API_KEY` — an env var, never an argv secret.
- `PIR_SUBAGENT_DEPTH` carries the nesting depth across the process boundary so
  the global cap stays effective.
- A parallel batch returns an error if any leg fails; a broken worker is never
  reported as a successful batch.

## Detached runs

`pir foreman run/status/logs/abort/approve/deny/resume/clean` reuses the `jobs`
supervisor (`pir jobs`). A detached run is a normal `pir --mode json` process;
the mode plugin restores `foreman` from the `.mode.json` sidecar, so no separate
daemon protocol exists.

Manual approvals are asynchronous: the first run may settle at the blocked
delegation, then `approve`/`deny` appends the decision and starts a new run.
There is no long-lived multi-client daemon and no live TUI attach —
`logs --follow` plus `resume` cover monitoring and continuation.

## Plan mode

`/mode plan` keeps the main session read-only and exposes `submit_plan`. On
approval the run hands off to normal execution, and the plan text and decision
are stored durably in the journal. Detached plan approvals switch both the
journal and the sidecar to normal mode.

## Verification floor (`--check`)

A plain `normal` run had no correctness guarantee: a tool error was a result
and the loop continued. `--check` adds one — the run is not complete until the
declared command has actually run and succeeded.

```bash
pir -p "fix the duration parser" --check "cargo test duration"
pir -c --check "cargo test" --check "cargo clippy -- -D warnings"
```

The declared command becomes the run's execution contract:

- **It must actually run.** A tool result with exit 0 is required; saying
  "verified" or reasoning about correctness does not count.
- **It must run after the last mutation.** Verify → edit → claim done is
  rejected; evidence only counts when nothing changed after it.
- **It must match verbatim.** The executed string must equal one of the
  declared strings (trimmed); `cargo test` does not satisfy
  `cargo test --all`.
- **It is bounded.** Three nudges, then the run may finish but is reported
  **UNVERIFIED**, not as verified work.

An UNVERIFIED run still prints the model's answer, so `pir print` exits **3**
(not 0) and prints one stderr line naming the gate. `1` keeps its meaning: the
request itself failed. A run that failed before it could verify reports the
failure, not `3`.

A fabricated pass is possible in principle — `--check "cat absent.txt"` passes
if the model creates the file. The gate keeps the pass (a real fix and a
fabricated input look identical from the outside), but the prompt forbids
creating or editing anything to make the check pass, and `pir print` prints
`VERIFIED WITH WRITES` when a check already failed once and workspace writes
landed before it finally passed.

`--check` persists with the session: pass it again on `-c`/`--resume` to
replace the stored list; without it, the session keeps its checks. There is no
`settings.json` key. It does not gate `foreman` or `plan`: foreman has its own
independent reviewer, and plan installs the approved plan's contract.

## Known constraints

- **Approval waiting blocks the turn.** The approval gate returns
  `terminate: false` and asks the model (via prompt/notice text) to end its
  turn; the decision then arrives as a follow-up. Making the block
  `terminate: true` was tried and reverted: tool-call termination is a batch
  hint, not a suspend/resume primitive.
- **Headless background completion is resolved.** A background tool call that
  finishes after the terminal model turn used to be persisted but never
  consumed. The print host now does a bounded `wait_for_idle` before settling
  and, when a completion arrived, re-projects the session and runs one more
  turn (`should_replay_background`, capped by
  `AGENT_BEFORE_SETTLE_CONTINUATION_CAP`).
- **The durable engine is wired to `pir task`, not to foreman.**
  `crates/pir-durable/` is a high-fidelity port of `pi-durable` with committed
  state, a checkpointed task state machine (`Waiting{on}`/`Sleeping{until}`/`Wake`),
  a submission inbox and background tasks. The `full` binary exposes it through
  `pir task` and a `pir-core` `PhaseRunner` host. Foreman still uses its own
  journal, detached worker process and approval flow; moving foreman onto the
  durable scheduler would be a separate run-orchestration redesign, not part of
  the task host wiring.
