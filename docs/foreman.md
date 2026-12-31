# Foreman mode

`/mode foreman` runs a **read-only main session** that delegates implementation
to workers through `subagent`, gates each result through an independent
reviewer, and settles with a bounded rework loop. Three settings add durability,
approvals, isolation and detached runs on top of that default.

The verdict is **submitted evidence**, not parsed reviewer prose: the model
calls the `submit_evidence` tool with `verdict` `pass`/`fail` and a `summary`,
and the gate accepts `pass` only when the judge agent's latest `subagent` call
also succeeded. Foreman opts in with `EvidenceSpec::foreman()` (tool
`submit_evidence`, judge `reviewer`); the mechanism is not foreman-specific —
any mode registered with
`ModeDefinition::evidence(EvidenceSpec { tool, judge_agent })` gets the same
worker generations, 3-nudge budget, journal replay and delivery report under its
own tool and judge names. To define one, use
`evidence_with_procedure(spec)` so the shared procedure is written for your
judge and tool; see [define your own evidence mode](builtins.md#define-your-own-evidence-mode)
and the runnable `examples/evidence_mode.rs`.

Implementation: `crates/pir-builtin-mode/` (the engine-free domain:
`mode.rs` — the `ModeId` label, `Phase`, `delegation.rs`, `settings.rs`,
`approvals.rs`, `journal.rs`, `plan_file.rs`, `panel.rs`), the mode *host* in
`crates/pir-core/src/plugins/builtin/mode/`, and this mode's own plugin in
`crates/pir-core/src/plugins/builtin/foreman.rs`; detached CLI:
`src/main_cli/foreman_mode.rs`.

`foreman` and `plan` are two builtins, not two branches of one. `builtin:mode`
owns the singular state (the active mode, the approval queue, the journal, the
execution contract, the status cells, the band and the panel); `builtin:foreman`
and `builtin:plan` each register a `ModeDefinition` — label, read-only
allowlist, prompt section, initial phase — through
`crates/pir-core/src/plugins/mode_registry.rs`. The engine resolves a label
through that registry, so a third-party native plugin can define a mode without
touching the engine; `tests/mode_registry.rs` drives an `audit` mode defined
only by a test plugin to prove it.

## The foreman surface

Foreman is a different operating regime — worktree isolation, a reviewer gate,
an approval queue that can block a run — so the interactive TUI gives it a
surface of its own instead of three abbreviations on the shared status line:

- **The band.** While foreman or plan mode is active, one row sits under the
  editor: `Foreman · delegating · 2 checks (flag) · review pending · /approvals
  · ctrl+shift+m`. It speaks the dock's language (`Todos · 1/2 completed ·
  ctrl+shift+t`, `Agents · 2 running · ctrl+shift+a`): the mode name, what it is
  doing, then the details that matter right now. It deliberately does not repeat
  `MODE:`/`PHASE:` — those are the footer cells, one row below — and it names
  `/approvals` rather than a count, because `APPROVALS:` in the footer already
  carries the number. A setting appears only when it is not the default
  (`worktree=on`, `router=process`, `approvals=manual`), so a default session's row
  is just the mode, its activity and the key. It is built in priority order, so
  a narrow terminal drops the details before the mode and the key. A normal session grows no
  row.
- **The panel.** `ctrl+shift+m`, `/foreman panel`, or a bare `/foreman` in an
  interactive session opens the full-screen view, ordered by what a user opens
  it for: an `Action needed:` / `No action needed` banner; a `Now:` sentence
  with the lane, worker round and checks; a `Workers:` section with one row per
  live worker (`◐ worker · task · running · 12.3s · 3 turns · 4.2k tok ·
  last line`, failures showing `error: …`); a `Usage:` line splitting main and
  worker tokens, cache hit, turns, cost and context percentage; a `Last
  delivery:` line pointing at `/foreman report`; then the plan when the mode
  keeps one; then the approval queue with each pending id and summary; and
  `Settings` last, because configuration is reference rather than activity.
  `Esc` closes it. A host without a UI is pointed at `/foreman status`, which
  prints the same state as text.
- **Live workers and usage.** The subagent activity board publishes its runs
  on the `subagents_progress` bus channel; the mode host turns those rows into
  the band's `workers 1 running · 1 done` and `84k tok` segments and the
  panel's `Workers:`/`Usage:` rows. The main agent's own spend is booked from
  each assistant `message_end` only while a mode (or an approved-plan contract)
  governs the session, so an ordinary normal session pays nothing for it.
- **Deciding from the panel.** The panel is interactive when a UI opens it:
  `j`/`k` or `↑`/`↓` moves the marker, `a` approves, `d` denies, and `r` denies
  with feedback. `r` applies to worker delegations as well as plans: the editor
  title names the kind (`Deny worker <id> with feedback`), and the foreman
  receives the same `FOREMAN APPROVAL DENIED` follow-up with a `User feedback:`
  block so it picks a different approach instead of retrying. `/approvals`
  offers the same `Deny worker #<id> with feedback…` row.
- **The delivery report.** When a foreman run settles `Verified` or
  `Unverified`, the mode emits one report per (worker generation, verdict) and
  keeps it for `/foreman report` (also journaled, so it survives a resume
  without re-emitting the same generation's report). It lists the
  changed files the workers wrote/edited (from `write`/`edit`/`apply_patch`
  tool calls), the submitted evidence verdict and summary (`Verification:
  reviewer PASS — "…" (visual: …)`), declared check results, worktree branch
  outcomes
  (`merged, worktree cleaned` / `kept at …` / `merge failed: …`), delegated
  (worker + reviewer) and main usage breakdowns, the total with cache-hit
  percentage and cost, and a `Next:` step. An `UNVERIFIED` report replaces the headline with `Reason:`
  (failed worker, reviewer FAIL evidence, or gate exhaustion) and
  `Verification: not verified`. The gate messages themselves (`foreman_gate`,
  `verification_gate`, `foreman_report`) have native message renderers, so any
  host that surfaces them as custom messages shows a titled card with wrapped
  text instead of a `[customType]` JSON dump. In the live TUI the first
  reviewer-gate nudge is printed as a wrapped warning notice
  (`FOREMAN GATE: …`), which is what puts the requirement in the transcript;
  later nudges and the boundary drafts stay in the session file.

Both surfaces read live state on every repaint, so a phase change, a new worker
row or a newly queued approval appears without reopening anything. The pending
count has exactly one home — the footer's `APPROVALS:` cell — so there is no
second badge row above the editor.

## Commands

```text
/mode foreman | normal | plan | auto
/foreman [panel|status|report|clean]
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

Each mode definition carries its own allowlist (`delegation.rs`); the
definition decides, so the engine matches no label:

```text
foreman:  subagent, send_to_agent, read, grep, find, ls, tool_search, todo,
          bg_status, bg_abort
plan:     submit_plan, subagent, send_to_agent, bash (read-only), read, grep,
          find, ls, tool_search, todo, bg_status, bg_abort
```

`send_to_agent` is in both lists because the supervising session must be able
to steer the workers it started. Plan mode's `bash` is gated at the tool-call
seam by `readonly_bash_violation`: only `git status|diff|log|show`, `ls`,
`pwd`, `cat`, `head`, `tail`, and `wc` with workspace-relative paths, and no
shell metacharacters.

`submit_plan` is in plan's list only — that is why normal and foreman hide it,
and why a build without `builtin:plan` has neither the mode nor the tool.
Everything outside the active list is blocked, so the main session cannot edit
files itself. Child tool sets are narrower:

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
daemon protocol exists. The group is compiled with the `foreman` builtin, not
with `subagent` alone: `run`, and the continuation `approve`/`deny` start, both
need the mode definition — a build without it has no `pir foreman` at all
instead of a command whose child would settle back to normal mode.

Manual approvals are asynchronous: the first run may settle at the blocked
delegation, then `approve`/`deny` appends the decision and starts a new run.
There is no long-lived multi-client daemon and no live TUI attach —
`logs --follow` plus `resume` cover monitoring and continuation.

## Plan mode

`/mode plan` keeps the main session read-only and exposes `submit_plan`. On
approval the run hands off to normal execution, and the plan text and decision
are stored durably in the journal. Detached plan approvals switch both the
journal and the sidecar to normal mode. `/plan` toggles the mode
(`/plan enter|exit` states the direction; `status|panel|approve|deny|clear`
remain), and `--plan` loads both builtins and starts the first session in plan
mode. In the plan panel, `a` approves and implements locally, `d` denies, `r`
requests changes, and `w` approves & delegates: the contract is installed and
the session switches to foreman so the plan's tasks go to workers under the
reviewer gate. `/approvals` exposes the same action as the
"Approve plan #… & delegate to workers" entry.

Plan mode is `builtin:plan` — a plugin that registers a `ModeDefinition` and the
`submit_plan` tool; the mode host owns the approval. It replaces the third-party
`pi-plan` package (`zx06/pi-packages`), and `NATIVE_PRECEDENCE` drops an
installed `pi-plan` when the native one is enabled, so the two `/plan` commands
never coexist. `pi-plan`'s `[DONE:n]` step markers are **not** understood: the
plan's steps are the `tasks` array described below.

### Plan of record

A submitted plan is written next to the transcript as
`<session>.plan.json` (pruned with the other sidecars when the session is):

```json
{
  "version": 1,
  "plan": "1. split the plugin\n2. give plan a panel",
  "approach": "chosen: a mode plugin; rejected: a core branch",
  "files": [
    { "path": "src/plugins/builtin/plan.rs", "change": "split the panel out" }
  ],
  "diff": "--- a/src/plugins/builtin/plan.rs\n+++ b/src/plugins/builtin/plan.rs",
  "verification": ["cargo test", "cargo clippy"],
  "tasks": [
    { "id": 1, "subject": "split the plugin", "acceptance": "cargo test -p pir-builtin-mode", "status": "done" },
    { "id": 2, "subject": "give plan a panel", "status": "pending" }
  ],
  "revisedAtMs": 1760000000000,
  "approval": "plan-3",
  "decision": "approved",
  "decidedAtMs": 1760000003000
}
```

- `version` is checked on read: a newer file is refused rather than guessed at.
- `approach`, `files` (`{path, change}`), and the optional `diff` are the
  review-only half of a submission: the plan panel and `/approvals` render
  them so the approver sees the chosen approach and the shape of the change.
  None of it is applied as a patch; approval installs the execution contract.
- `tasks` is what `submit_plan` requires (`subject` per step, ordered); each
  step may carry its own `acceptance` check. The list is
  also carried into the execution contract, so an approved plan's checklist
  survives into normal execution and a resume. An executing run updates it with
  `plan_step` (`{steps: [{id, status}]}`, status `pending|in_progress|done`);
  the write is atomic, mirrored into the journal as `plan_progress`, and
  `x/y steps` in the band follows it.
- `approval` is the id the decision queue knows the plan by.
- `decision` (`approved|denied|expired|cancelled`) and `decidedAtMs` are the
  sidecar's own record. The journal stays authoritative, but a script or a
  detached `pir foreman approve` sees the outcome without replaying it. A
  superseded plan is not decidable, and leaving plan mode marks a pending plan
  `cancelled` instead of leaving it looking pending.
- A plan from before `tasks` existed still loads: the field is
  `#[serde(default)]` and an absent list is an empty plan, not a corrupt one.

The whole file is read on every panel frame, so `/plan panel` and the band show
the plan the session actually holds. A read error (corrupt JSON, a newer
version) is reported in the panel instead of masquerading as "no plan".
`/plan status` prints it, `/plan approve [id]` and `/plan deny [id] [feedback]`
decide it, and `/plan clear` withdraws it (withdrawing a still-pending approval
first); a decided one lives on in its execution contract. If the model writes
a plan-shaped answer as prose instead of calling `submit_plan`, plan mode emits
one follow-up nudge per user prompt to submit it; the nudge budget cannot loop.

The surface:

- **Immediate approval.** A new plan submission (the first time that approval
  id is created) emits `plan_panel_open` on the plugin bus, and `builtin:plan`
  opens the pending plan panel itself — no chord, no command. The open is
  skipped when the host has no UI or no transcript, and the same approval id
  never opens twice while its panel is showing. The submit gate's block reason
  is a short "Plan approval pending (<id>); decide it in the plan panel or
  with /approvals" with the same stop-and-wait instruction, and the transcript
  renders that blocked call as an amber `· blocked` awaiting-approval card
  rather than a red failure.
- **The band** adds `3/7 steps` while plan mode is active, and `awaiting
  approval` only while a decision is actually queued: the sidecar's `approval`
  id is written at submission, so the band and the panel both read "still
  waiting" from the journal's pending records instead. The checks segment reads
  `2 checks (plan)` — the plan's acceptance commands are the checks, so they
  are one segment rather than two counts of the same commands. It points at
  `ctrl+shift+n`, the plan panel, not the foreman one. The same single-writer
  row foreman uses, so the two modes never fight over the footer.
- **The panel** (`ctrl+shift+n`, `/plan panel`) is the plan's own full-screen
  view: `Plan · 1/2 steps · awaiting approval`, then `· approved <id>` or
  `· denied <id>` once the user decides — the sidecar only records the id at
  submission, so both surfaces read the verdict from the journal. The sidecar
  path sits on its own row, the plan prose is wrapped before the checklist,
  the checklist is `✓`/`◐`/`○` rows, and the acceptance commands follow.
  `↑/↓` and `PgUp/PgDn` scroll (`g`/`G` jump); the last row keeps the key hint.
  While a decision is queued, `a` approves, `d` denies, and `r` pre-fills
  `/plan deny <id> ` in the editor so the revision request can carry feedback.
  `Esc` closes it; it re-reads the file every frame, so a decision appears
  without reopening it.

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

The check is editable mid-session with `/check`:

- `/check` prints the current commands and their source (`flag` or a planned
  task's `plan`).
- `/check set <command>` replaces the list, persists it to
  `<session>.checks.json`, and refuses a command that can never fail (`true`,
  `:`, `exit 0`) — such a "check" would report VERIFIED without proving
  anything.
- `/check clear` removes the memory copy AND the sidecar (so a restart does not
  re-arm the check the user just dropped) and retires the contract a `--check`
  line armed. An approved plan's contract is not affected; that needs
  `/plan clear --force`.

The commands are refused while a run is in flight: the floor arms at the prompt
boundary, so changing it mid-run would change what the running task is graded
on.

The floor is owned by the `mode` builtin, so the flag needs it on the plan: a
run whose extensions exclude `builtin:mode` (`--no-extensions`,
`disabledBuiltinExtensions: ["mode"]`, or a replacement that claims the `mode`
command) is refused at startup with an error naming `-e builtin:mode` rather
than running with the check silently dropped.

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
