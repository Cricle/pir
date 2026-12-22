# Updating the upstream baseline

`pir` is a Rust reimplementation of upstream TypeScript `pi` (now published
under the `@earendil-works` scope). It tracks upstream on its own schedule: an
audit wave reviews a released upstream tag, ports what applies to the Rust
surface, and then moves the recorded baseline.

This page is the procedure `scripts/check-upstream-drift.cmd` refers to. Run it
whenever upstream cuts a release you want to absorb.

## 1. Fetch and establish the range

```bash
cd ../pi                      # or set PI_UPSTREAM_DIR
git fetch --all --tags --prune
git tag | sort -V | tail -5   # confirm the release tag you are targeting
```

Record the range you are auditing:

```bash
git rev-list --count v1.8.0..origin/main           # unreleased commits, record only
git rev-list --count --no-merges v1.5.2..v1.8.0    # the release range
git log --no-merges --pretty="%h %s" v1.5.2..v1.8.0 -- packages/coding-agent/src packages/ai/src
```

`packages/coding-agent/src` and `packages/ai/src` are the ported surface. The
rest of the tree (Chord, P2/P3 lanes, evals, scripts, CI, docs) maps to nothing
in `pir` and is recorded as N/A.

## 2. Classify every candidate commit

The method (established by the earlier drift audits) is:

- **Landed** — the behavior exists in `pir`; cite `crates/...:line`.
- **Partial** — part exists; say exactly what is missing.
- **Open** — nothing in `pir`.
- **N/A** — nothing to port (TS tooling, engines `pir` does not have, tests of
  upstream-only subsystems).
- **Unverified** — a candidate whose mapping cannot be decided from the diff;
  resolve it before closing the wave.

A commit is only `Landed` with a real grep hit. Never infer from the subject
line alone. Record the result for the wave (one line per commit) in the
`Upstream sync (pi <tag>)` section of `CHANGELOG.md`, so the next wave can diff
its own conclusions.

## 3. Map through MAPPING.md

`MAPPING.md` is the module-level TS → Rust map. Use it to find where a
behavior belongs, and update its row when the port lands. A new upstream
module with no row means either a missing port or a genuine N/A — decide, and
record which.

## 4. Port with tests

Every ported behavior carries a regression test in `tests/` (run
`scripts/which_harness.sh <suite>` to find which merged harness includes a file).
New test files must be registered in the matching `tests/g_*.rs` group and
regenerated with `scripts/gen_merged_tests.ps1`; `autotests = false` means an
unregistered file never runs.

Breaking or wire-visible changes also update the affected page under `docs/`
and, for protocol shapes, `schemas/`.

## 5. Run the gates

```bash
cargo fmt --all -- --check
cargo clippy --workspace --exclude pir-native-shell --all-targets --all-features --locked -- -D warnings
cargo test -p pir-sdk --test zz_merged_1        # ... through zz_merged_8
cargo test --workspace --exclude pir-native-shell --doc --locked
python -I scripts/check_docs.py
python -I scripts/check_pwa.py
python -I scripts/check_site.py
```

Every line above is a step CI actually runs. The list is not a summary — it is
the same work, and leaving a line out means CI finds the defect instead of you.
The doctest line is the one that bit: a doc comment whose ```` ```text ```` block
had ```` ```json ```` on the next line closed the outer fence, so rustdoc
compiled the surrounding prose as Rust and the step failed on a file nobody had
touched. Fence an example that itself contains fences with four backticks.

`check_pwa.py` and `check_site.py` exist because two surfaces have no build step
in CI: the phone PWA is plain ES modules with no bundler, and the site
navigation is parsed out of the markdown indexes by `nav.rs::parse`. Neither had
a test, so an import typo or a re-layered index was a browser-only failure.
`check_site.py` also runs `scripts/perf/field_facts.py --check`, so a site that
quotes a campaign it has not regenerated fails here.

If a shim (`crates/pir-js-runtime/assets/js/*.js.txt`) changed, also
regenerate its assets before testing:

```bash
python scripts/gen_shims_deflate.py
cargo run --bin pir-gen-bytecode --features extensions
```

Editing a shim text without regenerating loads the stale blob (the guard
header records the payload, not the source) and the shim-hygiene tests fail.

## 6. Move the baseline

Only after the wave is green, update `.migration-info`:

```
commit=<full upstream hash>
date=<YYYY-MM-DD>
pending_drift=<summary of what remains open, or "none">
upstream_pi_version=<tag>
```

Keep `pending_drift` honest: list the Open/Partial items the next wave must
continue with, not a bare version number.

## Not part of a sync wave

- Unreleased `main` commits: record them in the audit document, but do not port
  them until they ship in a tag — unless one is a critical fix you need now.
- Large subsystem additions (new protocol families, a new extension runtime
  model): audit and plan first; they land as their own wave.
- Upstream test scaffolding and evals: these test TypeScript internals that
  have no Rust counterpart.