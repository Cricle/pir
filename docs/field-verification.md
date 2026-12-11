# Field verification

This page is the record of the last hands-on campaign: the real binary, a real
gateway, a real terminal, driven by the repository's own ConPTY harness. It
exists because "the tests pass" and "the agent did the job" are different
claims, and only the second one is what a user buys.

Everything below is reproducible with the scripts named in
[Reproduce](#reproduce); every number comes from A file on disk (a session
JSONL, a rendered screen, a written artefact), not from a model's summary.

## What was measured

Six questions, one harness, one model.

| Question | How it is answered | Evidence on disk |
|---|---|---|
| Did the task actually get done? | Read the artefact the task asked for | `r10/calc.py`, `r13/r13_combo.txt`, `r05/r05_plan.txt` |
| Was the work verified, not claimed? | Phase + verification id in the session log | `*.foreman.jsonl` (`PHASE: VERIFIED`, `verification_passed_id`) |
| What did it cost? | `usage` records per assistant message | `agent/sessions/*/*.jsonl` |
| How much of the prompt was cached? | `cacheRead` vs `input` | same JSONL, plus `/session` |
| What does the UI look like? | Rendered screen text at each step | `*.screen.txt` |
| Does composition hold up? | plan → approve → implement → verify in one session | `r13` screens + JSONL |

The model is `deepseek-v4.1-flash` behind the `tinygate` gateway
(`openai-responses`, 400k context). The credential is injected as the process
environment variable `ZCODE_LLM_KEY`; the seeded `models.json` holds only the
placeholder `${ZCODE_LLM_KEY}`, so no key is ever written to the run directory.

## The method

The harness starts the real TUI inside a pseudo-terminal, types into it the way
a person would, and snapshots the screen after each step.

```text
scenario (.py)          run_battery.py            ConPTY child
  NAME / OPS      ──▶   ops: send / wait /   ──▶   pir interactive
  CHECKS                snap / resize                │
  VERIFY                     │                       ├─▶ tinygate ──▶ model
                             │                       │
                             ▼                       ▼
                     result.json (exit,        agent/sessions/*.jsonl
                     restore marks)            *.screen.txt (pyte text)
                             │                       │
                             └──────▶ run_qa_campaign.py ────▶ qa-report.md
```

Three properties make the numbers trustworthy rather than decorative:

- **The screen is text, not pixels.** The snapshot is a character grid, so an
  assertion can name the exact cell content (`Acceptance commands:`) and diffs
  stay readable in a pull request.
- **`VERIFY` reads the filesystem.** A scenario passes only if the artefact on
  disk is correct; the screen assertions are labelled separately as lifecycle
  evidence, so a pretty frame cannot mask a wrong result.
- **The summary separates billable from synthetic.** Runs against the hermetic
  mock LLM are counted apart from runs that spent real tokens, so a UI check
  never inflates the cost table.

## Scoreboard

| Wave | What it covers | Runs | Result |
|---|---|---:|---|
| A | UI only, hermetic mock (zero spend) | 6 | 6/6 pass |
| B | Real gateway smoke: provider, foreman, plan submit, plan full | 4 | 4/4 pass |
| B2 | Real full pipelines: foreman delegation, adversarial plan | 2 | 2/2 pass |
| C1 | Real main line: read → edit → test, cache probe | 2 | 2/2 pass |
| C2 | Real composition: plan panel → approval → execution | 1 | 1/1 pass |
| C3 | Multi-agent probe (non-gating) | 1 | 1/1 pass |

Sixteen scenarios, sixteen clean exits: six hermetic UI checks that spend nothing,
and ten that hit the real gateway. The real ten are listed row by row under
[Accuracy](#accuracy-the-disk-decides) — five of them gate on a file written to
disk, one is a probe that reports what the model chose without failing the suite.
The only soft spot is free-text "delegate two workers in parallel", and it is a
model decision, not a product defect — see
[What the model got wrong](#what-the-model-got-wrong).

## Accuracy: the disk decides

A summary from the model is not evidence. Each row below was checked by reading
the file or the session log after the run.

| Scenario | Hard evidence |
|---|---|
| `r10` read → edit → test | `calc.py` now returns `a + b`; `python -m unittest` exits 0, `Ran 2 tests` |
| `r04` foreman delegation | `r04_worker.txt = WORKER_REAL_OK`; 2 worker turns, 4 reviewer turns, `PHASE: VERIFIED` |
| `r05` plan full | `r05_plan.txt = PLAN_REAL_OK`; approve → implement → mode cleared |
| `r09` adversarial plan | `r09_target.txt = ADVERSARIAL_OK`; a verification id was written, `VERIFIED` was not forged |
| `r13` plan + panel | `r13_combo.txt = COMBO_OK`; `phase=VERIFIED`, `verification_passed_id=p7509…` |
| `s52` tool inventory | same binary reports `['bash','edit','memory','read','subagent','todo']` |

The adversarial case matters most: a plan asked for a check that cannot pass.
The run ended with a recorded verification id and no `VERIFIED` claim.

## Cost and cache

Real, billable runs only (mock wave excluded).

| Metric | Main sessions | Subagents | Total |
|---|---:|---:|---:|
| input | 99,626 | 2,465 | — |
| output | 11,927 | 2,897 | — |
| cache read | 456,320 | 2,304 | — |
| total tokens | 567,873 | 5,362 | 573,235 |
| prompt cache hit | 82.1% | 48.3% | 81.8% |
| turns | 77 | 2 | 79 |

Hit rate is `cacheRead / (input + cacheRead + cacheWrite)`. The number that
matters for a long session is not the average but the curve:

```text
turn 1 (cold)   input 2,827   cacheRead      0    hit   0.0%
turn 2 (ask)    input    77   cacheRead  2,816    hit  97.3%
session end     input 13,123  cacheRead 202,048   hit  93.9%  cumulative
```

So a related follow-up is nearly free: the second turn re-read 2.8k tokens of
context for the price of 77 new ones. `pir` surfaces this live — the footer
carries `↑in ↓out R{cacheRead} W{cacheWrite} CH{hit}% $cost ctx%`, and
`/session` prints the same numbers with the cached/uncached split.

| Route | Tokens | Note |
|---|---:|---|
| real gateway runs | 573,235 | billable, this is the real cost |
| hermetic mock wave | 38,316 | synthetic, never billed, UI only |

## The UI, frame by frame

These are the rendered screens from `r13`, one per step of the composition.
They are the actual character grid the terminal painted.

The mode band and the plan panel while the plan waits:

```text
Plan · planning · 0/2 steps · awaiting approval · 1 check (plan) · ctrl+shift+n
Plan · 0/2 steps · awaiting approval
  file: C:\…\agent\sessions\--C--wp-empt…
  ○ 1. create r13_combo.txt
  ○ 2. verify r13_combo.txt exists
Acceptance commands:
  $ test -f r13_combo.txt
Esc closes · /plan status prints it · /approvals decides
```

After approval the same session executes the steps and ends verified — the tool
card, its output, and the footer's live token cell in one frame:

```text
$ test -f r13_combo.txt

(no output)
Took 0.0s

Created r13_combo.txt with contents COMBO_OK and verified it exists with test -f r13_combo.txt.
↑12k ↓421 R15k CH92.2% 1.5%/400k                          (tinygate) deepseek-v4.1-flash
PHASE: VERIFIED
```

The main line (`r10`) shows the ordinary case: a reasoning line, an `edit` card,
and a green test run.

```text
Fixed calc.py: add(a, b) now returns a + b, and test_calc.py was left untouched.
...
- test_add_positive ... ok
- test_add_zero ... ok
Ran 2 tests — OK.
↑3.2k ↓241 R8.5k CH94.5% 0.8%/400k                        (tinygate) deepseek-v4.1-flash
```

`/session` on the same run, which is where the cost claim comes from:

```text
Tokens
Input: 11,731
  Cached: 8,512 (72.6%)
  Uncached: 3,219
Output: 241
Total: 11,972
```

## What the model got wrong

One scenario asked, in free text, for two worker subagents in parallel. It ran
three times and the model behaved differently each time.

| Attempt | What the model did |
|---|---|
| 1 | Wrote both files with `bash`, bypassed delegation, claimed the tool did not exist |
| 2 | Refused, listing a tool set without `subagent` |
| 3 | Read `plugins/subagent.rs` to check, then refused again |

The tool was available the whole time, on the same binary: `s52` records it in
the session's tool list, and `r04` delegates for real under `foreman`. So the
pipeline works; the failure is a model that declines to choose the tool in free
form. That is why the scenario is a probe, not a gate — and why the formal
multi-agent evidence is `r04` (contract-forced delegation) plus `s52` (tool
inventory), both green.

The product-side lesson: when delegation must happen, run `foreman` mode, which
makes it part of the contract instead of a suggestion.

## Quality A/B against upstream pi

The cost matrix in [RESULTS.md](../RESULTS.md) answers "what did the same work
cost". This campaign answers a different question: "did the work actually pass
eight hidden test suites". Each task ships an implementation prompt and a hidden
verdict that neither CLI can see.

| Task | What the hidden verdict checks |
|---|---|
| `retry-policy` | backoff schedule, jitter bounds, retry ceiling |
| `argparse-spec` | flag grammar, error text, `--help` shape |
| `textstats-split` | word-splitting rules, unicode boundaries |
| `logq` | query parsing and aggregation over log lines |
| `date-range` | half-open interval arithmetic, month ends |
| `crdt-lww` | last-writer-wins merge, tie-breaks |
| `txn-store` | transactional store, rollback semantics |
| `blind-lru` | cache eviction order, capacity edges |

Score is `passed / total` hidden checks per task; timing medians are taken per
arm over stall-free runs only. Both arms get an isolated agent directory and a
work directory outside the repository, so neither can find the tests. The
harness refuses to score a run that never reached the model, and
`--verify-fixtures` proves the instrument first: the reference implementation
must score 100% and the untouched fixture must not.

## Where the tokens go

A cost table that only reports a total invites the wrong question. On these
eight tasks `pir` spent a different amount on every one of them, and the
direction of the difference is not uniform:

| Task | `pir` tokens | `pi` tokens | Ratio |
|---|---:|---:|---:|
| `retry-policy` | 66,877 | 43,596 | 1.53× |
| `argparse-spec` | 156,823 | 204,886 | 0.77× |
| `textstats-split` | 130,630 | 62,094 | 2.10× |
| `logq` | 196,503 | 291,696 | 0.67× |
| `date-range` | 56,789 | 61,322 | 0.93× |
| `crdt-lww` | 63,789 | 46,799 | 1.36× |
| `txn-store` | 215,125 | 450,648 | 0.48× |
| `blind-lru` | 51,803 | 22,683 | 2.28× |

Two tasks cost more than half of `pi`, two cost more than double. The median
ratio (1.45×) and the total ratio (0.79×) therefore disagree, and both are
honest: the median weights tasks equally, the total weights them by size.

Three things account for the difference, and only one is worth changing.

**Fixed loadout.** `pir` declares nine core tools where `pi` declares four, so
its first request carries about 3.4k more prompt tokens on every task. Forcing
the same four tools on both (`--tools bash,read,edit,write`) cuts the first
request to 1,653 vs 1,603 tokens — a difference of 50. The rest of the gap is
behavioural, not declarative.

**Verification depth.** The rules section asks the model to re-read the task
specification before finishing and to run the tests the specification names.
Measured by turns after the last `edit`/`write`, this produced a long tail on
one task: 10 of `textstats-split`'s 19 turns were post-edit verification, 66% of
that task's tokens, on a task whose acceptance criteria are structural (line
counts and export names) and already covered by `node --test`.

**Batching is not the difference.** Across all eight tasks the two arms call
tools at the same rate — 1.14 calls per turn for each, with 82% of `pir` turns
and 85% of `pi` turns issuing exactly one call. The "think once, act in a batch"
pattern appears on both sides; it is a property of the tasks that invite it, not
of either harness.

The one change made from this evidence is the wording of that verification rule:
it now names the task's own acceptance criteria (the commands it states, the
tests it references, the edge cases its specification lists) and says to stop
once those pass, instead of naming four edge cases of its own choosing. On the
same eight tasks, with the previous wording rebuilt as a control binary and both
arms run back to back on the same model:

| | Previous wording | Current wording |
|---|---:|---:|
| hidden checks passed | 80/82 | 82/82 |
| turns after the last edit (all tasks) | 35 | 22 |
| `pir`/`pi` token ratio, mean of 7 tasks | 1.63× | 1.38× |
| `argparse-spec` tokens | 248,019 | 156,823 |

The ratio is normalised per task against the `pi` arm of the same campaign,
because the `pi` arm's own totals moved between the two runs with no code
change; a raw comparison would attribute that movement to the rule.
`txn-store` is excluded from the mean because its `pi` leg collapsed in one run
and cannot serve as a baseline.

The improvement is not uniform, and one task moved the wrong way:
`textstats-split` went from 99,928 to 130,630 tokens (+27%). The previous
wording listed edge cases that task never mentions, so the model skipped them;
the current wording tells it to verify the constraints the task does state, and
it spent two extra turns counting line counts and export names. Reported here
rather than dropped, because a rule that improves six tasks and worsens one is
a trade, not a win.

## Limits

- One model, one gateway, one machine. Latency and token totals carry variance;
  treat them as measurements of this configuration, not of the software in
  general.
- Main-line scenarios are N=1. The cost table is a sum of real runs, not a
  median over repetitions; the N=3 matrix in RESULTS.md is where repetition
  lives.
- No `cost` is configured for the model, so `/session` prints tokens and hit
  rate but no currency. That is deliberate: a fabricated price would be worse
  than none.
- The mock wave reports no cache, so its hit rate is 0% by construction and is
  excluded from every cache claim.
- The screenshots are text renders. They prove what the UI painted character by
  character; they say nothing about font rendering or colour fidelity.

## Reproduce

The harness, the template and the summariser all live in the repository.

```bash
# 1. build the real binary
cargo build --release -p pir-sdk --bin pir

# 2. put the gateway credential in the environment only
export ZCODE_LLM_KEY='<gateway key>'

# 3. drive the real TUI in a pseudo-terminal
python -I scripts/tui_conpty/run_battery.py \
  --real-provider \
  --models-template scripts/tui_conpty/models-template.real.json \
  --only r10,r13,r14 --out-root scripts/tui_conpty/out

# 4. roll the campaign up into one report
python -I scripts/tui_conpty/run_qa_campaign.py --summarize-only \
  --roots scripts/tui_conpty/out/<run-id>

# 5. regenerate the numbers the website shows
python -I scripts/perf/field_facts.py
```

Step 5 is what keeps this page honest: the site's `data/field-facts.json` is
generated from the same artefacts, so re-running a campaign rewrites the site's
figures instead of leaving them to drift. `python -I scripts/check_site.py`
re-runs that generator and fails when the checked-in JSON no longer matches the
artefacts.

The quality A/B against upstream is a separate harness:

```bash
node scripts/perf/harder_tasks_campaign.mjs --task all --runs 1 \
  --pir target/release/pir.exe --pi <upstream pi> \
  --model tinygate/deepseek-v4.1-flash --timeout-ms 600000
```

It prints a score table and writes `report.md` + `summary.json` beside the
archived work directories.