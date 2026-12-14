#!/usr/bin/env bash
# Measure the size of the SDK feature tiers, all artifacts built with the same
# `release-size` profile so the columns are comparable.
#
# Two artifact kinds:
#   * `pir-minimal` — the zero-optional-feature executable (no `sdk`, no
#     provider, no tools, no session);
#   * `examples/quickstart` — a library consumer (`pir::sdk` + `sdk-testkit`
#     for its scripted provider), which is what an embedder links. Each row
#     adds features on top of `sdk,sdk-testkit`.
#
# Every row's binary is copied to a per-row file right after its build, because
# cargo reuses the same `examples/quickstart` output path for every feature set
# (a re-measure of the shared path would report whichever build happened last).
#
# Usage:
#   scripts/size_matrix.sh     # build + measure every row
#
# Output: one line per row (bytes, MiB, package count), then a Markdown table.
# The package count is the normal-dependency closure, so a row that pulls a big
# tree shows it even when the linker strips most of the code.

set -euo pipefail

cd "$(dirname "$0")/.."

CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target-size}"
export CARGO_TARGET_DIR
out="$CARGO_TARGET_DIR/size-matrix"
mkdir -p "$out"

features_tiers=(
  "sdk,sdk-testkit"
  "sdk,sdk-testkit,session,skills"
  "sdk,sdk-testkit,session,skills,provider-openai"
  "sdk,sdk-testkit,session,skills,provider-openai,tools"
)

bytes_of() {
  stat -c %s "$1" 2>/dev/null || stat -f %z "$1"
}

mib_of() {
  # MiB = 1024^2 bytes, printed with two decimals.
  awk -v b="$1" 'BEGIN { printf "%.2f", b / 1048576 }'
}

pkg_count() {
  local tier=${1:-}
  if [[ -z "$tier" ]]; then
    cargo tree --no-default-features -e normal --prefix none 2>/dev/null
  else
    cargo tree --no-default-features --features "$tier" -e normal --prefix none 2>/dev/null
  fi | sed 's/ v.*//' | sort -u | wc -l | tr -d ' '
}

# cargo names the executable with an `.exe` suffix only on Windows; resolve
# whichever exists so the same script works on a Unix host.
exe_of() {
  local base=$1
  if [[ -f "$base.exe" ]]; then
    echo "$base.exe"
  else
    echo "$base"
  fi
}

printf '%-52s %12s %8s %6s\n' "artifact / features" "bytes" "MiB" "pkgs"

cargo build --profile release-size --no-default-features --bin pir-minimal
minimal_bytes=$(bytes_of "$(exe_of "$CARGO_TARGET_DIR/release-size/pir-minimal")")
printf '%-52s %12d %8s %6s\n' "pir-minimal (no optional features)" \
  "$minimal_bytes" "$(mib_of "$minimal_bytes")" "$(pkg_count)"

rows=()
for tier in "${features_tiers[@]}"; do
  cargo build --profile release-size --no-default-features --features "$tier" \
    --example quickstart
  saved="$out/quickstart-${tier//,/+}"
  cp "$(exe_of "$CARGO_TARGET_DIR/release-size/examples/quickstart")" "$saved"
  bytes=$(bytes_of "$saved")
  pkgs=$(pkg_count "$tier")
  printf '%-52s %12d %8s %6s\n' "quickstart ($tier)" "$bytes" "$(mib_of "$bytes")" "$pkgs"
  rows+=("$tier|$bytes|$pkgs")
done

echo
echo "| Artifact | Features | Bytes | MiB | Deps |"
echo "|---|---|---:|---:|---:|"
echo "| \`pir-minimal\` | (none) | $minimal_bytes | $(mib_of "$minimal_bytes") | $(pkg_count) |"
for row in "${rows[@]}"; do
  IFS='|' read -r feats bytes pkgs <<<"$row"
  echo "| \`quickstart\` | \`$feats\` | $bytes | $(mib_of "$bytes") | $pkgs |"
done
