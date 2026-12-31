#!/usr/bin/env bash
# Build and run the offline pir SDK examples in their documented feature shapes.
#
# - Offline examples run with the scripted provider: no network, no API key.
# - The two network examples (`real_endpoint`, `proxy`) are compile-checked
#   only; this script never sends a request.
# - Each example is built with the MINIMAL feature set it declares in
#   `Cargo.toml` (`required-features`), plus the optional feature its own run
#   command documents (`tools`, `subagent`, `extensions`).
# - Exits nonzero on the first failure (`set -e`).
#
# Usage:
#   scripts/run_examples.sh
#   CARGO_TARGET_DIR=/path/to/target scripts/run_examples.sh
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo_root/target}"

step() {
    printf '\n==> %s\n' "$*"
    "$@"
}

run() {
    local example="$1"
    # `--no-default-features` also drops the default TLS backend, and the TLS
    # features are mutually exclusive (both/neither are compile errors), so the
    # examples always name one explicitly.
    local features="$2,tls-native"
    step cargo run --example "$example" --no-default-features --features "$features"
}

check() {
    local example="$1"
    local features="$2,tls-native"
    step cargo check --example "$example" --no-default-features --features "$features"
}

# One pass over every example whose declared requirements this shape meets
# (the session example and the per-builtin/runtime examples are checked with
# their own features below). Every SDK example now uses `pir::sdk::testing`,
# so the offline test doubles live behind `sdk-testkit`.
step cargo check --examples --no-default-features --features "sdk,sdk-testkit,tls-native"

# Core offline examples: `sdk` + `sdk-testkit` for the scripted provider.
run quickstart "sdk,sdk-testkit"
run streaming "sdk,sdk-testkit"
run plugin "sdk,sdk-testkit"
run control "sdk,sdk-testkit"

# Durable runtime (the default-on `durable` feature / `pir-durable` crate):
# host timer + report + native fallback.
run dev_durable_timers "durable"

# Durable runtime: on_report vs timer report, set_timer phase lifecycle.
run dev_durable_reports "durable"

# The only example that persists/attaches transcript files.
run sessions "sdk,sdk-testkit,session"

# Real file edit + real shell test suite. The example needs `bash` on PATH;
# it does not skip when bash is absent, so a broken host fails this step
# instead of silently passing. That is deliberate — a skipped repair step
# would make the only end-to-end edit+test example vacuous.
run mini_coding "sdk,sdk-testkit,tools"

# Persistent-session extras: compaction evidence, and lifecycle subcommands
# (start|fork|inspect take args, so this one is compile-checked only).
run session_compaction "sdk,sdk-testkit,session"
check session_lifecycle "sdk,sdk-testkit,session"

# Builtin matrix: real todo replay, memory autoRecall/isolation, tool-search,
# tool-repair, subagent.
run builtins_matrix "sdk,sdk-testkit,session,tools,todo,memory,tool-search,tool-repair,subagent"

# Typed SDK error paths (no model/context/tool/concurrency/shutdown).
run sdk_error_paths "sdk,sdk-testkit"

# Proxy is network-only at runtime; compile-check it in its minimal shape.
check proxy "sdk,sdk-testkit"

# Built-in coding tools (optional for the `tools` example).
run tools "sdk,sdk-testkit,tools"

# Compiled-in builtin.
run builtin "sdk,sdk-testkit,subagent"

# JS extension runtime.
run extension "sdk,sdk-testkit,extensions"

# Real provider: network-only at runtime and needs a wire adapter then;
# compile-check the example's declared (adapter-free) shape.
check real_endpoint "sdk,sdk-testkit,session,skills"

# Image generation: both examples are network-only at runtime, and the
# `cargo check --examples` above already compiles their declared shape
# (`required-features = ["sdk"]`), so they are deliberately not re-checked here:
# the `sdk-testkit` shape this script builds pulls in the C dependencies
# (`zstd-sys`, `libsqlite3-sys`) those two examples do not need.

printf '\nAll offline examples passed; network examples compile.\n'
