# The verification floor (`--check`)

A plain `normal` run had no correctness guarantee: a tool error was a result
and the loop continued. `--check` adds one — the run is not complete until the
command you declared has actually been executed and succeeded.

```bash
pir -p "fix the duration parser" --check "cargo test duration"
pir -c --check "cargo test" --check "cargo clippy -- -D warnings"
```

## What it does

The declared command becomes the run's execution contract, which is the same
gate the plan lane uses:

- **The command must actually run.** A tool result with a zero exit status is
  required. Saying "verified" or reasoning about correctness does not count.
- **It must run after the last mutation.** Verify, then edit, then claim done
  is rejected — evidence only counts when nothing changed after it.
- **It must match verbatim.** The executed command string has to equal one of
  the declared strings (trimmed). `cargo test` does not satisfy
  `cargo test --all`. The prompt therefore states the exact command.
- **It is bounded.** Three nudges, then the run may finish but is reported
  **UNVERIFIED** rather than as verified work.

## Fabricated passes

A gate is only as good as what it measures, and `--check` measures an exit
status. Measured on a live `pir print --check "cat absent.txt"` run: the model
created `absent.txt` and re-ran the command, so the gate legitimately saw exit
0 while nothing was actually verified.

The gate keeps the pass — a real fix and a fabricated input look identical from
the outside (`--check "npm test"` after a build step has exactly the same
shape), and a gate that guesses would be worse than one that reports. Two
things make the shape visible instead:

- **The prompt forbids it.** The injected block and every gate nudge say not to
  create or edit anything for the purpose of making the check pass. With that
  instruction present, the same live run stopped and reported the check as
  unsatisfiable instead of creating the file (exit 3).
- **The shape is reported.** When the check already failed once and workspace
  writes landed before it finally passed, `pir print` prints

  ```text
  pir: VERIFIED WITH WRITES: this check already failed once in this run, and workspace writes landed before it finally passed. ...
  ```

  The run still exits 0 — it did pass — but the line says how. A first-time
  pass, and a write-then-check build flow, stay silent: only
  "failed → wrote → passed" is reported.

## Exit status

An UNVERIFIED run still prints the model's answer to stdout — the answer is
real, only the proof is missing — so a caller that checks nothing but the exit
status would read "claimed done" as "verified done". `pir print` therefore
exits **3** (not 0) and prints one line to stderr naming the gate:

```text
pir: run finished UNVERIFIED — the declared --check was never satisfied. The output above is the model's claim, not a verified result.
```

`1` keeps its meaning: the request itself failed (`stopReason: "error"`, or a
truncated final response in text mode). A run that failed **before** it could
verify reports the failure, not `3`: "the request broke" outranks "it finished
without proof", and a truncated answer has not finished at all. A script can
therefore distinguish "the run broke" (1) from "the run finished without
proving the work" (3) from "verified" (0) with nothing but the exit code.

## Why a flag, not a setting

A verifier is per project — `cargo test` in this repo, `npm test` in the next —
so it is not a machine-wide preference. It persists **with the session**: pass
it again on `-c`/`--resume` and it replaces the stored list; without it, the
session keeps the checks it was started with. There is no `settings.json` key,
deliberately (the 67 flat keys are already too many).

## What it does not do

- It does not choose the command for you. `--check` is the source of truth;
  the model cannot pick a weaker check and pass.
- It does not gate `foreman` or `plan`. Foreman has its own independent
  reviewer; plan installs the approved plan's contract on approval. The
  declared-check floor arms only in a plain `normal` run, and never replaces a
  real plan contract when one is active.
- It does not affect runs with no `--check`. With nothing declared, behaviour
  is byte-for-byte what it was before the floor existed.