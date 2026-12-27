#!/usr/bin/env bash
# CI/local gate for the phone stack: the standalone central relay
# (`pir-phone-server`), the engine-free phone logic crate
# (`pir-builtin-phone`), and the phone feature of the SDK that hosts the
# builtin. Runs from the repo root.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo check -p pir-phone-server
cargo test -p pir-phone-server

# The `pir-builtin-phone` suites cover the relay URL/token resolution and the
# protocol mapping the server tests mock at the socket. They are cheap and
# would otherwise only be compiled by `--all-targets`, never executed.
cargo test -p pir-builtin-phone
cargo clippy -p pir-phone-server -p pir-builtin-phone --all-targets -- -D warnings

# The agent-side half of the stack lives behind the SDK's `phone` feature;
# `cargo check -p pir-phone-server` cannot see it.
cargo check -p pir-sdk --features phone
