# Performance profile

`pir` has an opt-in performance profile. The default is **balanced**, which
keeps the historical tool loadout, unlimited tool-result text, compaction
thresholds, and turn limits unchanged.

> **The balanced default tool loadout is a documented SUPERSET of upstream pi.**
> With no `--tools` / `settings.defaultTools`, a full build declares the
> registration-active core nine plus the default-active builtin tools (the 15
> listed in [`FEATURES.md`](FEATURES.md) §3.1; the former `python` builtin was
> removed, so the pre-removal "24 tools / ~+33 KB / ~+8.3k tokens" figures are
> one tool higher than the current build), where upstream pi's implicit set is
> four (`read`, `bash`, `edit`, `write`). The extra five core tools are pir
> capabilities (in-process grep/find, `ls`, the scheduler-owned background
> controls) and the builtins are the default-on extension layer; the recorded
> cost is ~+33 KB of `tools[]` JSON (~+8.3k tokens) on the first request.
> [`FEATURES.md`](FEATURES.md) §3.1 is the canonical list, rationale and
> measurement. `efficient` (below) and `--tools read,bash,edit,write` both
> select the upstream four; `--no-extensions` leaves the core nine; no tool
> becomes unreachable either way (the registry is never filtered by the
> selection).

Two things that used to inflate that `tools[]` payload without adding a
capability, both measured on a live `pir print` request body (20 269 B for
"hi", 15 377 B of it tools):

- **A mode-only tool stayed declared on every normal run.** `submit_plan`
  exists only in plan mode and the mode plugin says to hide it everywhere else,
  but `pir print` answered `SessionService::all_tools()` with an empty list (the
  trait default), so the hide hook had nothing to filter and the declaration
  shipped in every request (881 B). Print now publishes its registry before the
  contract is applied.
- **Two schemas repeated their own prose.** `todo`'s `updates.items` carried a
  second full copy of the property set (1 837 B), and `subagent`'s `tasks` /
  `chain` items repeated five option descriptions verbatim (1 250 B). Both now
  declare the same fields and enums with the prose kept once at the top level.

Together: **20 269 B → 17 641 B** (−13%) with the same eleven tools and the
same callable set.

## Selecting a profile

Three ways, in increasing scope:

| Where | How | Reaches the read/bash output caps? |
|---|---|---|
| Per invocation | `pir --perf-profile efficient …` | yes |
| Per process | `PIR_PERF_PROFILE=efficient pir …` | yes |
| Per project | `"performance": {"profile": "efficient"}` in settings.json | **no** |

The settings-file form is the one subtle case: it selects the profile's turn,
token and context budgets, but not the tool-output caps, because those are
applied by the CLI/watcher layer before a settings file is resolved. Set
`PIR_TOOL_OUTPUT_MAX_*` if a settings-file profile must also shrink tool
output.

```json
{
  "performance": {
    "profile": "efficient"
  }
}
```

## What `efficient` changes

`efficient` is intended for cost/latency-sensitive unattended runs and A/B
measurements. It selects these defaults (each field can be overridden):

| Setting | Efficient default |
|---|---:|
| `toolResultMaxBytes` | 24 KiB |
| `read`/`bash` output cap | 1,000 lines / 24 KiB — applied by `--perf-profile efficient` or `PIR_PERF_PROFILE=efficient`; a settings-file `performance.profile` does not reach these caps (`PIR_TOOL_OUTPUT_MAX_*` overrides) |
| `softTurnBudget` | 24 turns |
| `hardTurnBudget` | 48 turns |
| `maxTotalTokens` | 250,000 |
| `subagentMaxTurns` | 100 |
| `subagentMaxTotalTokens` | 100,000 |
| `contextFilesMaxBytes` | 64 KiB |
| bash command timeout | 30s default |
| broad-search guard | **on by default in every profile**; reject `find /`, recursive grep/rg over `/tmp`/home, and `cd /tmp` + project search/test |

## Prompt rules

The profile also changes the four pir-only `<rules>` bullets: `efficient` keeps
the three that mirror hard gates (read-before-edit, literal paths,
broad-search) and omits only the advisory final self-check
("Before finishing, re-read the task specification…"). That bullet has no
matching tool/agent gate and upstream `buildRules` has no equivalent. `balanced`
keeps all four. The omission is implemented as prompt rule options, not as a
fixture-specific or tool-specific exception.

## Read-before-edit

The read gate itself stays active in both profiles. `edit-partial` (the
default) is the middle setting: a partial read may edit with a warning, while a
never-read or stale file is still refused, and `write` still requires a full,
unchanged read.

| `PIR_READ_BEFORE_EDIT` | Behavior |
|---|---|
| `off` | no check at all |
| `warn` | proceed with a warning |
| `edit-partial` *(default)* | partial read: edit warns; stale/never-read: refused; `write` strict |
| `edit-warn` | partial **and** stale reads warn; `write` strict |
| `enforce` | the old strict gate: a full, fresh read is required for every edit |

Case-insensitive; `0`/`false`/`disabled` = `off`, `warning` = `warn`, and an
unset or unrecognized value resolves to `edit-partial` in both profiles.

## Broad-search guard

The guard is controlled by `tools.broadSearchGuard` (default `true`). Set it
to `false` only when a workflow intentionally needs whole-filesystem searches:

```json
{"tools":{"broadSearchGuard":false}}
```

## Tool selection

In `efficient` mode the implicit tool selection is the core four tools
(`read`, `bash`, `edit`, `write`), matching upstream `pi`. Every other
registered tool remains available through an explicit `defaultTools` or
`--tools` selection; MCP direct tools keep their registration-activation
behavior. A tool result longer than `toolResultMaxBytes` is shortened with a
head/tail marker before it reaches the model; the full payload remains in the
session/UI data.

## Measuring task quality (`scripts/perf/harder_tasks_campaign.mjs`)

The five hidden-test tasks (`retry-policy`, `argparse-spec`, `textstats-split`,
`logq`, `date-range`) each ship a `fixture/` (what the model starts from), a
`reference/` (a full solution) and a `hidden/` verdict. A task is a usable
measuring instrument only when **both** ends are real — `reference/` scores
100% and `fixture/` does not. The harness proves that before any model runs:

```bash
node scripts/perf/harder_tasks_campaign.mjs --verify-fixtures
```

It prints one row per task (`reference`, `fixture`, usable) and exits 0 when
every task is usable, 2 otherwise. A normal campaign runs the same check first
and aborts instead of producing scores; `--skip-fixture-check` overrides that,
and both the console and the written report/summary then say the benchmark is
unverified.

`argparse-spec` is why the gate exists: its `reference/` behaved one way while
the `README.md` the model is told is "the source of truth" described another, on
two points — the `.option` of `UNEXPECTED_VALUE` for `--no-name=value` (the
reference reports the positive `name`, the README could be read as the literal
`no-name`), and `"abc\` (the reference reports `DANGLING_ESCAPE`, the README's
"unclosed quote throws `UNMATCHED_QUOTE`" reads as `UNMATCHED_QUOTE`). Both
model families picked the README-literal reading, so the task silently capped
every model at 20/22 while the score looked like a capability gap. The README
now states both rules explicitly, and the gate confirms the fixture start point,
the reference and a from-the-docs implementation agree (0/22, 22/22, 22/22).

Two more things this harness does not measure, worth knowing before reading a
table:

- **A single run is not a score.** The same release binary scored 17, 18 and 20
  out of 22 on `argparse-spec` across three runs (the 17 was the same
  `.option`-spelling mistake in three tests at once). Use `--runs` ≥ 3 and read
  the median; a one-run difference between CLIs is noise.
- **`pi` can exceed the per-leg timeout** on the same task (901 s vs pir's 203 s
  in one campaign), so a task where `pi` looks "as good" may be reading a
  truncated leg.

## Budgets and what stops a run

The soft turn budget only injects a transient convergence instruction into the
remaining requests of the current run. It is never added to the session
transcript, message events, or resumed history. The hard turn budget and
cumulative token budget terminate an incomplete run with an identifiable
`StopReason::Error`, so a truncated run is never reported as a success.

`subagentMaxTurns` / `subagentMaxTotalTokens` bound every child run the
`subagent` tool starts (single, chain, parallel, inline and process executors).
They do not replace the per-run budgets: a child stops at whichever limit is
lower, and a subagent budget stop is reported as `Subagent token budget
exceeded` / a turn-cap error instead of a successful result. `PIR_SUBAGENT_MAX_TURNS`
and `PIR_SUBAGENT_MAX_TOTAL_TOKENS` override the settings values; `0` removes
the corresponding cap.

## Without a settings file

Use the CLI flag or the process-local switch when a settings file is not
desired:

```bash
pir --perf-profile efficient --mode json --print ...
PIR_PERF_PROFILE=efficient pir --mode json --print ...
```

## See also

- [`settings.md`](../../settings.md) — the `performance` key and every budget field
- [`environment-variables.md`](../../environment-variables.md) — `PIR_PERF_PROFILE`,
  `PIR_TOOL_OUTPUT_MAX_*`, `PIR_SUBAGENT_MAX_*`, `PIR_READ_BEFORE_EDIT`
- [`FEATURES.md`](FEATURES.md) §3.1 — the canonical default-tool list and the
  measured cost of the superset
