#!/usr/bin/env bash
# Feature-matrix gate: every documented SDK configuration must compile and the
# bin profiles must run.
#
# Rows (count is asserted below so this comment cannot drift):
#   core   68 library rows: the boundary cases `docs/architecture.md#features` promises first
#          (bare minimal core, minimal + CLI, tui/extensions/...), then each
#          non-provider feature alone — every selectable root-package feature in
#          Cargo.toml except `default`/`full`/`js-jit`/`telemetry-testing`/
#          `sdk-testkit` has its own row (`sdk-testkit` is an opt-in test-double
#          add-on, not a shipping surface; `mimalloc-alloc` is a binary-only
#          switch with a `bin(cli,mimalloc-alloc)` row),
#          including the seven per-tool leaves
#          `tool-read`/`tool-bash`/`tool-powershell`/`tool-edit`/`tool-write`/
#          `tool-ls`/`tool-background`, their `tool-leaves` union, the `tools`
#          meta-feature, `grep-find`, `print`, `rpc`, `export-html`, `env`,
#          `env-daemon`, `session`, `skills`, `sdk`, `client`, `durable`,
#          `catalog`, `otel`), then each `provider-*` family alone,
#          then high-risk pairs/triples (`tui,extensions`, `tui,tool-edit`
#          for the edit tool + preview seam, `tui,image-tools` for the read
#          attach path + the preview, `tools,grep-find` for the two
#          independent tool families, `grep-find,env-daemon` for the shared
#          `ignore` walker, `extensions,provider-*` for the shared
#          `rsa`/`hmac` backends, `server,client` for both wire ends,
#          `server,phone`, `subagent,tool-search,todo`, `sdk,provider-openai`
#          for the documented sdk-headless profile, `sdk,session,skills`),
#          the documented slim profiles (`no-js`, `tui-slim`), and finally
#          `all-features` and the default `full` build. `rpc` alone
#          deliberately does NOT imply `export-html` (see the smoke row
#          below); `env-daemon` implies `env`, and `env` alone is a
#          dependency-only row (no daemon, no ops). `tui-slim` deliberately
#          omits `env-daemon` (the documented loss: adding it would pull
#          `ignore` and the 4.9k-line daemon into the measured slim profile);
#          `no-js` keeps it. `tools` is the meta-feature over the seven
#          leaves; `grep-find` is an INDEPENDENT leaf (it does not imply
#          `tools` or any `tool-*`; the `tool-grep`/`tool-find` split is
#          deferred). `js-jit` (a tier of the `extensions` runtime) is covered
#          by the `all-features` row; the test-only `telemetry-testing` gets
#          no row. The bare `minimal` row IS the zero-feature profile
#          (`--no-default-features` builds `pir-minimal`), not a feature name.
#   bin     20 binary rows: the CLI binary's manifest minimum is `cli`
#          (Cargo.toml `required-features`); `cli,tool-read` (the partial
#          leaf build), `cli,tools`, `cli,tools,image-tools` (the inline image
#          attach path), `cli,grep-find` (the independent search leaf),
#          `cli,sdk` (the embedding facade alongside the binary), `cli,mcp`,
#          `cli,mcp-sd`, `cli,subagent`, `cli,tool-repair`, `cli,tool-search`,
#          `cli,extensions` (the JS extension runtime; implies codemode),
#          `cli,codemode` (the sandbox alone: rquickjs without SWC/SQLite/zstd),
#          `cli,brush`, `cli,client`, `cli,env-daemon`,
#          `cli,provider-openai` (headless), `cli,tui,provider-openai`
#          (tui-slim), `cli,mimalloc-alloc` (the allocator switch, which lives
#          in `src/main.rs` and has no `--lib` shape), and the default
#          `full` build.
#          `cli,mcp` is also one of the per-builtin slim rows: the other
#          `cli,<builtin>` rows (subagent/tool-repair/tool-search/extensions)
#          pin the same slim-profile promise as `cli,todo` in docs/architecture.md
#          §6 (only the named builtin compiles in; the rest report the
#          documented "not compiled into this build" error).
#          The `cli` row is the real toolless binary; `cli` itself implies
#          `print`, `rpc` and `export-html`, so every bin row compiles all
#          three. `bin(cli)` is also the `env-daemon` off-arm;
#          `bin(cli,env-daemon)` is the on-arm.
#   sdk     2 consumer rows: the `tests/sdk_consumer_*.rs` public-surface pins
#          (lane regression suites excepted), which an embedder compiles
#          against the bare crate plus the optional `sdk` feature
#          (`--no-default-features --features sdk`). The bare-crate
#          `minimal` row deliberately does NOT compile them: `pir::sdk` does
#          not exist without the feature (no stub).
#   smoke   8 runtime rows: one per runtime-tested bin profile (`cli`, `cli,tool-read`,
#          `cli,tools`, `cli,mcp`, `cli,provider-openai`,
#          `cli,tui,provider-openai`, `full`), plus `off(rpc,export-html)`,
#          which runs `tests/rpc_export_off.rs` in an
#          `rpc`-without-`export-html` build and pins the exact documented
#          `export_html` off-error (the in-process RPC server answers it before
#          attaching a session). Smoke rows may carry an optional third
#          `|test-target` field; it defaults to `feature_off_surface`.
#          `cargo test --test feature_off_surface` builds the `pir` bin for
#          that exact profile (via CARGO_BIN_EXE_pir), then checks `--version`,
#          the documented missing-feature error for an absent surface (the
#          `full` row has none absent, so it runs `--version` + the print mock
#          only), and a print-mode run against a local OpenAI-SSE mock (the
#          `cli` row has no wire adapter and asserts the documented provider
#          error instead). `cli,mcp` also covers the `mcp`-without-`mcp-sd`
#          arm; the slim `--tools grep`/`--tools <core>` diagnostics live in
#          the same target (`#[cfg(not(feature = "grep-find"))]` and the
#          per-leaf `#[cfg(not(feature = "tool-*"))]` arms), because `g_tools`
#          pulls sibling suites that need `tui`/`extensions`. Those diagnostic
#          runs ride the `pir rpc` host, not print: `cli` profiles do not build
#          the embedded catalog, so print fails at model resolution before the
#          loadout the diagnostics come from.
#          `smoke(cli,tool-read)` pins the partial build: `read` is available
#          while every other leaf reports its own missing feature.
#   TOTAL 136 cargo invocations (96 root-package rows + 40 support-crate rows).
#
# It runs in the cargo target dir the caller selects (`CARGO_TARGET_DIR`,
# default `target-alt`); lanes run it in their own `target-lane-*` dir so an
# sweep never touches the foreman's `target/`. ALL rows run even after
# a failure — the point of a matrix is the complete list of broken
# configurations — and any failed row makes the script exit 1 with the failing
# rows named. Exit 2 = wrong working directory / missing manifest.
set -u
# Resolve the repo root from this script's own location, then verify it really
# holds the workspace manifest. Walking up until `Cargo.toml` appears makes the
# script independent of how deep in `scripts/` it is invoked from (a copied or
# relocated checkout still works), and the guard turns a wrong root into a clear
# exit 2 instead of a pile of "could not find Cargo.toml in some parent" rows.
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)" || exit 2
REPO_ROOT="$SCRIPT_DIR"
while [ ! -f "$REPO_ROOT/Cargo.toml" ] && [ "$REPO_ROOT" != "$(dirname "$REPO_ROOT")" ]; do
  REPO_ROOT="$(dirname "$REPO_ROOT")"
done
[ -f "$REPO_ROOT/Cargo.toml" ] || { echo "FEATURE MATRIX: no Cargo.toml above $SCRIPT_DIR" >&2; exit 2; }
cd "$REPO_ROOT" || exit 2

TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target-alt}"
export CARGO_TARGET_DIR="$TARGET_DIR"
export CARGO_INCREMENTAL=0
mkdir -p "$TARGET_DIR" || exit 2

# Parallelism. Every row is an independent `cargo check`/`cargo test` over the
# SAME package with a different feature set, so the verification is identical
# whether the rows run one at a time or at once — only the scheduling changes.
#
# Why parallelising needs separate target dirs: cargo takes a lock on
# `CARGO_TARGET_DIR` per invocation, so N rows against one dir serialize
# regardless of how many workers exist. Each worker therefore gets its own
# `<TARGET_DIR>/matrix-shard-<n>` (derived from TARGET_DIR, so a caller's dir
# selection still governs where the bytes land, and the whole shard set can be
# deleted as one unit).
#
# Why parallelising actually helps: a row costs ~22-26 s even on a warm dir, and
# it is dominated by REBUILDING `pir-core` and its dependents because the
# feature set changed. Incremental compilation does not rescue that
# (measured: `CARGO_INCREMENTAL=1` still spent 22 s on the next row), so the
# only lever is overlapping different feature sets on different cores.
#
# Default 4: the host has 8 physical cores, and each shard's `cargo` already
# runs several rustc processes in parallel, so 4 shards keep every core busy
# without oversubscribing memory (a full dependency build per shard). Override
# with `MATRIX_JOBS=<n>`; `MATRIX_JOBS=1` keeps the old strictly serial
# behaviour.
MATRIX_JOBS="${MATRIX_JOBS:-4}"
case "$MATRIX_JOBS" in
  ''|*[!0-9]*) echo "FEATURE MATRIX: MATRIX_JOBS must be a positive integer" >&2; exit 2 ;;
  0) echo "FEATURE MATRIX: MATRIX_JOBS must be >= 1" >&2; exit 2 ;;
esac

CONFIGS=(
  "minimal|"
  "minimal+cli|--features cli"
  "tui|--features tui"
  "extensions|--features extensions"
  "context-mode|--features context-mode"
  "mcp|--features mcp"
  "mcp-sd|--features mcp-sd"
  "env|--features env"
  "env-daemon|--features env-daemon"
  "server|--features server"
  "client|--features client"
  "subagent|--features subagent"
  "mode|--features mode"
  "foreman|--features foreman"
  "plan|--features plan"
  "tool-repair|--features tool-repair"
  "tool-search|--features tool-search"
  "todo|--features todo"
  "phone|--features phone"
  "memory|--features memory"
  "tool-read|--features tool-read"
  "tool-bash|--features tool-bash"
  "tool-powershell|--features tool-powershell"
  "tool-edit|--features tool-edit"
  "tool-write|--features tool-write"
  "tool-ls|--features tool-ls"
  "tool-background|--features tool-background"
  "tool-leaves|--features tool-read,tool-bash,tool-powershell,tool-edit,tool-write,tool-ls,tool-background"
  "tools|--features tools"
  "grep-find|--features grep-find"
  "brush|--features brush"
  "image-tools|--features image-tools"
  "image-resize|--features image-resize"
  "image-protocol|--features image-protocol"
  "print|--features print"
  "rpc|--features rpc"
  "export-html|--features export-html"
  "session|--features session"
  "compaction|--features compaction"
  "skills|--features skills"
  "jobs|--features jobs"
  "checkpoint-cli|--features checkpoint-cli"
  "sdk|--features sdk"
  "provider-openai|--features provider-openai"
  "provider-anthropic|--features provider-anthropic"
  "provider-google|--features provider-google"
  "provider-bedrock|--features provider-bedrock"
  "provider-mistral|--features provider-mistral"
  "catalog|--features catalog"
  "durable|--features durable"
  "otel|--features otel"
  "providers-rest|--features provider-anthropic,provider-google,provider-bedrock,provider-mistral"
  "codemode|--features codemode"
  "tui+extensions|--features tui,extensions"
  "tui+tool-edit|--features tui,tool-edit"
  "tui+image-tools|--features tui,image-tools"
  "tools+grep-find|--features tools,grep-find"
  "grep-find+env-daemon|--features grep-find,env-daemon"
  "extensions+providers|--features extensions,provider-anthropic,provider-google,provider-bedrock,provider-mistral"
  "server+client|--features server,client"
  "server+phone|--features server,phone"
  "subagent+tool-search+todo|--features subagent,tool-search,todo"
  "sdk+provider-openai|--features sdk,provider-openai"
  "sdk+session+skills|--features sdk,session,skills"
  "no-js|--features cli,tui,env,env-daemon,server,client,subagent,tool-repair,tool-search,todo,context-mode,phone,memory,provider-openai,provider-anthropic,provider-google,provider-bedrock,provider-mistral,tools,grep-find,image-tools,session,skills"
  "tui-slim|--features cli,tui,tools,provider-openai,provider-anthropic,session,skills"
  "all-features|"
  "full|"
)
# The first two rows are spelled explicitly: "minimal" is the bare crate and
# "minimal+cli" is the bare crate plus the CLI argument surface. The "no-js"
# and "tui-slim" rows mirror the documented library profiles (docs/architecture.md
# §"slimming profiles"); "full" is the default build (it includes
# `image-protocol`); "all-features" is `--all-features`.
# The `tui` row (no `image-protocol`) compiles the text-fallback arm of
# `render_image_with_settings`; the `image-protocol` row compiles the
# halfblocks renderer.
BIN_CONFIGS=(
  "bin(cli)|--features cli"
  "bin(cli,tool-read)|--features cli,tool-read"
  "bin(cli,tools)|--features cli,tools"
  "bin(cli,tools,image-tools)|--features cli,tools,image-tools"
  "bin(cli,grep-find)|--features cli,grep-find"
  "bin(cli,sdk)|--features cli,sdk"
  "bin(cli,env-daemon)|--features cli,env-daemon"
  "bin(cli,client)|--features cli,client"
  "bin(cli,mcp)|--features cli,mcp"
  "bin(cli,mcp-sd)|--features cli,mcp-sd"
  "bin(cli,subagent)|--features cli,subagent"
  "bin(cli,tool-repair)|--features cli,tool-repair"
  "bin(cli,tool-search)|--features cli,tool-search"
  "bin(cli,extensions)|--features cli,extensions"
  "bin(cli,codemode)|--features cli,codemode"
  "bin(cli,brush)|--features cli,brush"
  "bin(cli,provider-openai)|--features cli,provider-openai"
  "bin(cli,tui,provider-openai)|--features cli,tui,provider-openai"
  "bin(cli,mimalloc-alloc)|--features cli,mimalloc-alloc"
  "bin(full)|"
)
SMOKE_CONFIGS=(
  "smoke(cli)|--features cli|feature_off_surface"
  "smoke(cli,tool-read)|--features cli,tool-read|feature_off_surface"
  "smoke(cli,tools)|--features cli,tools|feature_off_surface"
  "smoke(cli,mcp)|--features cli,mcp|feature_off_surface"
  "smoke(cli,provider-openai)|--features cli,provider-openai|feature_off_surface"
  "smoke(cli,tui,provider-openai)|--features cli,tui,provider-openai|feature_off_surface"
  "smoke(full)| |feature_off_surface"
  "off(rpc,export-html)|--features rpc|rpc_export_off"
)

# The lib/bin/smoke counts in the header are asserted, not asserted-by-nobody:
# a row added without updating the header (or a stale header) fails the gate
# before it spends any time compiling. The consumer count is asserted in the
# consumer phase below (its glob is only known there).
EXPECTED_LIB_ROWS=68
EXPECTED_BIN_ROWS=20
EXPECTED_CONSUMER_ROWS=2
EXPECTED_SMOKE_ROWS=8
if [ "${#CONFIGS[@]}" -ne "$EXPECTED_LIB_ROWS" ] ||
   [ "${#BIN_CONFIGS[@]}" -ne "$EXPECTED_BIN_ROWS" ] ||
   [ "${#SMOKE_CONFIGS[@]}" -ne "$EXPECTED_SMOKE_ROWS" ]; then
  echo "FEATURE MATRIX: row-count mismatch (lib ${#CONFIGS[@]}/$EXPECTED_LIB_ROWS, bin ${#BIN_CONFIGS[@]}/$EXPECTED_BIN_ROWS, smoke ${#SMOKE_CONFIGS[@]}/$EXPECTED_SMOKE_ROWS); update the header with the rows" >&2
  exit 2
fi

FAILED_ROWS=()
RUN=0

# The queue. A row is appended as one line of tab-separated fields:
#   `<label>\t<arg1>\t<arg2>\t…`
# Nothing queued here may contain a tab or newline, which holds for every
# feature/package/test name in the tables above.
PLAN_FILE="$TARGET_DIR/matrix-plan.tsv"
: > "$PLAN_FILE" || exit 2

queue_row() {
  label="$1"; shift
  RUN=$((RUN + 1))
  # Join with tabs. `printf` per field keeps a leading `-` safe (no echo/printf
  # option parsing) and preserves an empty argument list for the bare rows.
  {
    printf '%s' "$label"
    for arg in "$@"; do printf '\t%s' "$arg"; done
    printf '\n'
  } >> "$PLAN_FILE"
}

# Execute one plan line. The caller has already exported CARGO_TARGET_DIR to
# this shard's own dir, so the cargo invocation never contends with another
# worker's lock.
#
# Output discipline: the worker writes `<label>.status` / `<label>.tail` inside
# its shard dir — never to the terminal directly, because interleaved stdout
# from several concurrent cargo runs is unreadable. The parent replays every
# result in plan order at the end, so the transcript matches the serial run.
run_one() {
  local line="$1"
  local out_dir="$2"
  local label fields
  IFS=$'\t' read -r -a fields <<< "$line"
  label="${fields[0]}"
  local log="$out_dir/$label.log"
  local rc=0
  if [ "${SEPARATOR_ARGS[$label]+set}" = set ]; then
    # shellcheck disable=SC2086 # the stored value is the test binary's argv
    cargo "${fields[@]:1}" --locked -- ${SEPARATOR_ARGS[$label]} >"$log" 2>&1 || rc=$?
  else
    cargo "${fields[@]:1}" --locked >"$log" 2>&1 || rc=$?
  fi
  if [ "$rc" -ne 0 ]; then
    printf 'FAIL (rc=%s)\n' "$rc" > "$out_dir/$label.status"
    tail -20 "$log" > "$out_dir/$label.tail"
  else
    printf 'OK\n' > "$out_dir/$label.status"
  fi
}

# Split the plan round-robin into MATRIX_JOBS bucket files, so each bucket is a
# stable slice whose rows run serially inside one target dir. Round-robin keeps
# the expensive tail rows (support crates, `all-features`, `full`) from all
# landing in the same bucket.
split_plan() {
  local n="$1"; shift
  local i=0
  while IFS= read -r line; do
    printf '%s\n' "$line" >> "${PLAN_BUCKETS[$((i % n))]}"
    i=$((i + 1))
  done < "$PLAN_FILE"
}

# Worker: drain one bucket serially. Exported CARGO_TARGET_DIR is this shard's.
run_bucket() {
  local bucket="$1" out_dir="$2"
  local line
  while IFS= read -r line; do
    [ -n "$line" ] && run_one "$line" "$out_dir"
  done < "$bucket"
}

# Human-readable replay of every shard's result files, in plan order.
report_plan() {
  local i=0 line label
  while IFS= read -r line; do
    label="${line%%$'\t'*}"
    shard="${MATRIX_SHARDS[$((i % ${#MATRIX_SHARDS[@]}))]}"
    printf '%-28s ' "$label"
    if [ -f "$shard/$label.status" ]; then
      cat "$shard/$label.status"
      [ -s "$shard/$label.tail" ] && cat "$shard/$label.tail"
    else
      echo "NO RESULT"
    fi
    if ! grep -q '^OK$' "$shard/$label.status" 2>/dev/null; then
      FAILED_ROWS+=("$label")
    fi
    i=$((i + 1))
  done < "$PLAN_FILE"
}

# `--`-separated test arguments are kept aside per label; only the smoke and
# consumer rows have them.
declare -A SEPARATOR_ARGS=()

# run_row NAME ARGS... — queue one cargo invocation. Kept as the single
# entry point every row uses, so adding a row stays a one-line change.
run_row() {
  label="$1"; shift
  queue_row "$label" "$@"
}

# Split ARGS on `--`: cargo args go to the plan line, the test filter is stashed
# for run_one. (Cargo's `--` separates the test binary's argv.)
split_row() {
  label="$1"; shift
  cargo_args=()
  test_args=()
  after_separator=0
  for arg in "$@"; do
    if [ "$arg" = "--" ]; then
      after_separator=1
    elif [ "$after_separator" -eq 1 ]; then
      test_args+=("$arg")
    else
      cargo_args+=("$arg")
    fi
  done
  if [ "$after_separator" -eq 1 ]; then
    SEPARATOR_ARGS["$label"]="${test_args[*]}"
  fi
  queue_row "$label" "${cargo_args[@]}"
}

queue_or_split() {
  case " $* " in
    *" -- "*) split_row "$@" ;;
    *) run_row "$@" ;;
  esac
}

for row in "${CONFIGS[@]}"; do
  name="${row%%|*}"
  flags="${row#*|}"
  # `full` is the default build, `all-features` passes the cargo flag; every
  # other row is the bare crate plus the listed feature(s).
  args="--no-default-features"
  [ "$name" = "full" ] && args=""
  [ "$name" = "all-features" ] && args="--all-features"
  if [ -n "$flags" ]; then
    # shellcheck disable=SC2086 # the flags string is a deliberate word list
    queue_or_split "$name" check --lib $args $flags
  else
    queue_or_split "$name" check --lib $args
  fi
done

for row in "${BIN_CONFIGS[@]}"; do
  name="${row%%|*}"
  flags="${row#*|}"
  args="--no-default-features"
  [ "$name" = "bin(full)" ] && args=""
  if [ -n "$flags" ]; then
    # shellcheck disable=SC2086
    queue_or_split "$name" check --bin pir $args $flags
  else
    queue_or_split "$name" check --bin pir $args
  fi
done

# Consumer pins: each `tests/sdk_consumer_*.rs` is checked against the bare
# crate PLUS the optional `sdk` feature — `pir::sdk` is not compiled without it
# (there is no stub), and that is the embedder shape the docs advertise. The
# bare-crate `minimal` row above deliberately does not compile these targets.
# Discovery is a glob so a new pin row needs no edit here. Lane regression
# suites (`*_lane_*`, e.g. sdk_consumer_lane_f.rs) are not public-surface pins;
# the ordinary test shards still compile and run them, but they do not add a
# matrix row (the documented pins are named in docs/sdk.md).
shopt -s nullglob
consumers=()
for f in tests/sdk_consumer_*.rs; do
  case "$(basename "$f")" in
    *_lane_*) continue ;;
  esac
  consumers+=("$f")
done
shopt -u nullglob
if [ "${#consumers[@]}" -eq 0 ]; then
  printf '%-28s ' "consumer:*"
  echo "MISSING (no tests/sdk_consumer_*.rs — the surface pins disappeared)"
  FAILED_ROWS+=("consumer:*")
else
  if [ "${#consumers[@]}" -ne "$EXPECTED_CONSUMER_ROWS" ]; then
    printf '%-28s ' "consumer:count"
    echo "MISMATCH (${#consumers[@]}/$EXPECTED_CONSUMER_ROWS tests/sdk_consumer_*.rs — update the header)"
    FAILED_ROWS+=("consumer:count")
  fi
  for t in "${consumers[@]}"; do
    queue_or_split "consumer:$(basename "$t" .rs)" test --no-default-features --features sdk --test "$(basename "$t" .rs)" -- "$(basename "$t" .rs)"
  done
fi

# Runtime smoke: a profile that only compiles is not usable. Each row builds
# its small dedicated target; libtest receives the target's own tests directly.

for row in "${SMOKE_CONFIGS[@]}"; do
  name="${row%%|*}"
  rest="${row#*|}"
  flags="${rest%%|*}"
  target="${rest#*|}"
  args="--no-default-features"
  [ "$name" = "smoke(full)" ] && args=""
  queue_or_split "$name" test $args $flags --test "$target"
 done

# Extracted support crates. They are separate workspace packages, so every row
# above (which targets the root `pir-sdk` package) is blind to them. Each must
# build on its own with no default features AND with its full feature set: a
# published crate that only compiles as a dependency of the engine would break
# a consumer's `cargo install`.
#
# `pir-core` and `pir-tui` are here too: they are published workspace members
# (release.yml publishes both), so a feature that only compiles as a dependency
# of `pir-sdk` would break the crate's own consumers the same way. They are
# listed last because their no-default build takes the longest.
SUPPORT_CRATES=(
  pir-plugin-api
  pir-protocol
  pir-telemetry
  pir-ai-types
  pir-session
  pir-durable
  pir-builtins
  pir-builtin-subagent
  pir-builtin-mode
  pir-builtin-mcp
  pir-builtin-codemode
  pir-builtin-context-mode
  pir-builtin-tool-search
  pir-builtin-tool-repair
  pir-builtin-todo
  pir-builtin-memory
  pir-builtin-phone
  pir-js-runtime
  pir-core
  pir-tui
)
EXPECTED_SUPPORT_ROWS=40
SUPPORT_ROWS=0
for crate in "${SUPPORT_CRATES[@]}"; do
  queue_or_split "crate:$crate" check -p "$crate" --no-default-features --lib
  SUPPORT_ROWS=$((SUPPORT_ROWS + 1))
  # The all-features twin covers the gated rows (`grep-find` aliases in
  # tool-repair, the catalog's per-builtin features).
  queue_or_split "crate:$crate(full)" check -p "$crate" --all-features --lib
  SUPPORT_ROWS=$((SUPPORT_ROWS + 1))
done
if [ "$SUPPORT_ROWS" -ne "$EXPECTED_SUPPORT_ROWS" ]; then
  printf '%-28s ' "crate:count"
  echo "MISMATCH ($SUPPORT_ROWS/$EXPECTED_SUPPORT_ROWS support-crate rows — update the header)"
  FAILED_ROWS+=("crate:count")
fi

# --- execute the plan -------------------------------------------------------
# Every row is now queued in $PLAN_FILE. This is where the work actually
# happens: split into buckets, run each bucket in its own target dir.

PLAN_BUCKETS=()
MATRIX_SHARDS=()
for ((n = 0; n < MATRIX_JOBS; n++)); do
  PLAN_BUCKETS+=("$TARGET_DIR/matrix-bucket-$n.tsv")
  # A stale shard would replay last run's status files; start clean.
  d="$TARGET_DIR/matrix-shard-$n"
  rm -rf "$d"
  mkdir -p "$d" || exit 2
  MATRIX_SHARDS+=("$d")
done

split_plan "$MATRIX_JOBS"

echo "FEATURE MATRIX: $RUN rows across $MATRIX_JOBS parallel shard(s) (target dir: $TARGET_DIR)"

for ((n = 0; n < MATRIX_JOBS; n++)); do
  (
    cd "$REPO_ROOT" || exit 2
    export CARGO_TARGET_DIR="${MATRIX_SHARDS[$n]}"
    run_bucket "${PLAN_BUCKETS[$n]}" "${MATRIX_SHARDS[$n]}"
  ) &
done
wait

echo ""
report_plan

# Reclaim the shard target dirs: each is a full `pir-sdk` dependency build, and
# nothing needs them once the per-row status/tail files are folded into the
# report above. The parent `$TARGET_DIR` is the caller's and is left alone.
if [ "${MATRIX_KEEP_SHARDS:-0}" != "1" ]; then
  for d in "${MATRIX_SHARDS[@]}"; do rm -rf "$d"; done
  for b in "${PLAN_BUCKETS[@]}"; do rm -f "$b"; done
fi

echo ""
if [ "${#FAILED_ROWS[@]}" -eq 0 ]; then
  echo "FEATURE MATRIX: all $RUN configurations compile (target dir: $TARGET_DIR)"
  exit 0
fi
echo "FEATURE MATRIX: FAILED — ${#FAILED_ROWS[@]} of $RUN row(s) did not compile:"
for r in "${FAILED_ROWS[@]}"; do echo "  FAIL $r"; done
exit 1
