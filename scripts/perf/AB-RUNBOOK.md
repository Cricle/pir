# AB-RUNBOOK — pir vs pi A/B (2026-10-21)

Verified against the harness sources by the foreman (`run_ab.mjs --dry-run`
passes with no key, no binaries and no network). The `ar` gateway key is read
only from `PIR_AB_API_KEY`; it is never written to disk or printed.

## 0. Environment contract

| Variable | Required | Meaning |
|---|---|---|
| `PIR_AB_API_KEY` | **yes for a real run** | `ar` gateway key (`https://ai.1k0.com/v1`) |
| `PIR_AB_MODEL` | no | default `ar/gpt-5` (stay pinned) |
| `PIR_AB_BASE_URL` | no | rewrites the runtime copies only |
| `PIR_BIN` / `PI_CLI` | no | binaries; `run_ab` sets them for its child |

Set the key without shell history or a repo file, e.g. load it from your
secret store into the variable. **No key ⇒ only `--dry-run` is legal.**

## 1. Pre-flight (no key, no network)

```powershell
node scripts/perf/ab-ar/run_ab.mjs --dry-run
```

Expected: `PIR_AB_API_KEY: MISSING (required for a real run)`, binaries listed
as "existence checked only on a real run", and the exact child commands
printed. This proves the runner no longer resolves binaries too early.

## 2. Real campaign

```powershell
# canary first (2 runs); wall > 8 s or request-relative TTFT > 10 s ⇒ dirty window
node scripts/perf/ab-ar/run_ab.mjs --task probe --runs 2

# artifact/latency (NOT a quality score)
node scripts/perf/ab-ar/run_ab.mjs --task bird --runs 3
node scripts/perf/ab-ar/run_ab.mjs --task app  --runs 3

# quality (the only ranked quality signal)
node scripts/perf/ab-ar/run_ab.mjs --task quality --runs 5

# small end-to-end fixtures
node scripts/perf/ab-ar/run_ab.mjs --task quality --p3 --runs 3
```

## 2.1 Performance profile A/B

`pir` has an opt-in `efficient` profile (core-four tool loadout, bounded tool
results, turn/token budgets). It is not the default; enable it explicitly:

```powershell
$env:PIR_PERF_PROFILE = "efficient"
node scripts/perf/ab-ar/run_ab.mjs --task probe --runs 2
```

Or put `{"performance":{"profile":"efficient"}}` in the isolated
`settings.json`. Keep `balanced` for the default regression run and never mix
the two profiles in one summary.

## 2.2 Hidden-test task campaign (`harder_tasks_campaign.mjs`)

This is the 5-task, offline, hidden-test quality harness (not the gateway
`run_ab` lane above). It never needs the key: both CLIs are pointed at local
fixtures.

```powershell
# Prove the benchmark is a valid instrument. No model, no key, no network.
node scripts/perf/harder_tasks_campaign.mjs --verify-fixtures

# Then measure. The same check runs first and aborts the campaign if it fails.
node scripts/perf/harder_tasks_campaign.mjs --runs 3 --out C:\ab\run1 `
  --pir C:\wp\empty\pir\target-release\release\pir.exe `
  --pi C:\wp\empty\tools\pi-wrapper.cmd --model <provider>/<model>
```

The gate is the point. A task is usable only when **both** ends are real:

| side | requirement | why |
|---|---|---|
| `reference/` | scores **100%** | if the task's own solution cannot pass its own tests, the task is unsolvable and a low model score means nothing |
| `fixture/` | scores **< 100%** | otherwise the task is pre-solved and full marks mean nothing |

`--verify-fixtures` prints the table and exits 0 (all usable) or 2 (any task
unusable) without starting a leg. `--skip-fixture-check` runs anyway, but the
console warning and both the report and `summary.json` record
`fixture check: NOT RUN` — a number produced that way is not a capability
signal, and the artifact says so.

This gate exists because `argparse-spec` shipped a `reference/` that disagreed
with the README it calls "the source of truth" on two cases; every model family
read the README literally and was capped at 20/22, which looked exactly like a
capability gap. `--verify-fixtures` is how that gets caught before the numbers
are quoted.

Regression checks for the gate itself (run these after changing it — a gate
that cannot fail is not a gate): break `reference/`, pre-solve `fixture/`, and
delete a required part; each must make `--verify-fixtures` exit 2.

## 3. Interpretation rules

- Rank **only stall-free legs**. The shared gateway has intermittent 20–137 s
  stalls that hit both CLIs; a dirty run is registered, never ranked.
- Compare **per-request medians** (TTFT request-relative, wall) and
  **process-tree RSS**, not raw wall clock.
- `bird` is an artifact-shape check (`checkKind`, `qualityScore: false`);
  `app` grades the model with tests the model wrote (self-eval). Neither ranks
  implementation quality — the harness refuses `ab_bird --quality` by design.
- `p3` / `quality` are the quality numbers.
- Exit code 3 means verdict FAIL (not a harness error).

## 4. Analysis

```powershell
node scripts/perf/ab_timeline.mjs      # per-turn provider/stream/tools/idle + stall classification
node scripts/perf/ab_absolute.mjs      # all legs on one absolute timeline
```

## 5. Binary discipline

The runner records binary path/sha/version and **refuses an identical or stale
binary**. The release binary must be rebuilt (`cargo build --release`) after
the code under test, or the run is rejected. `target-alt\release\pir.exe` is
currently the 2026-10-19 build.
