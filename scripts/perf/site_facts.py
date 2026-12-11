#!/usr/bin/env python3
"""Produce the landing page's measured facts from THIS tree.

Run from the repository root after a release build:

    cargo build --release --bin pir
    python -I scripts/perf/site_facts.py           # human table
    python -I scripts/perf/site_facts.py --json    # machine form

Why this exists: the landing page used to quote numbers that came from a
planning document (`docs/archive/0.3.4-plan.md`) rather than from a measurement,
so they drifted -- it said 93 MB for a binary that had become 77 MB, and 152 ms
for a cold start that is 10.5 ms. Every row here is read out of this tree or
timed on this machine right now, and the page prints the date and the command
that produced it, so a reader can re-run the same thing.

What is measured, and what is deliberately not:

  * binary_bytes   the release `pir` executable, stat() size.
  * version_ms     `pir --version`, median of N fresh processes after a warmup.
                   This is spawn + arg parse + exit: the real floor a user feels.
  * deps_normal    distinct packages in `cargo tree -e normal` for the default
                   feature set -- the dependency closure an embedder inherits.
  * deps_sdk       same, for `--no-default-features --features sdk`.
  * tests          test count reported by `cargo nextest list`, when available.

NOT measured: pi/Node comparison timings. This repository does not vendor the
upstream npm package, and timing a checkout that is not part of the build would
be a number nobody else can reproduce. Rows that need upstream are emitted as
null with the reason, and the page does not render them.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent.parent


def human(n: float) -> str:
    """Format a byte count the way the site's size table does: two decimals.

    Two places, not one, because the crate-size rows next to these (8.67, 9.15,
    10.11 MiB) carry two — a 12.7 beside a 8.67 reads as a different kind of
    number when it is the same measurement.
    """
    if n >= 1 << 20:
        return f"{n / (1 << 20):.2f} MiB"
    if n >= 1 << 10:
        return f"{n / (1 << 10):.1f} KiB"
    return f"{n:.0f} B"


def cargo(*args: str) -> str:
    """Run cargo with the toolchain the repo is pinned to, when set."""
    env = dict(os.environ)
    return subprocess.run(
        ["cargo", *args],
        cwd=REPO,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        env=env,
    ).stdout


def binary_path(name: str = "pir") -> Path:
    exe = f"{name}.exe" if os.name == "nt" else name
    return REPO / "target" / "release" / exe


def time_version(exe: Path, runs: int) -> dict:
    """Median wall time of `--version` in a fresh process.

    The first spawn pays the OS's file-cache miss; timing it would report the
    disk, not the program. Three warmups run first and are discarded.
    """
    for _ in range(3):
        subprocess.run([str(exe), "--version"], capture_output=True)
    samples = []
    for _ in range(runs):
        started = time.perf_counter()
        subprocess.run([str(exe), "--version"], capture_output=True)
        samples.append((time.perf_counter() - started) * 1000)
    return {
        "median_ms": round(statistics.median(samples), 1),
        "min_ms": round(min(samples), 1),
        "max_ms": round(max(samples), 1),
        "runs": runs,
    }


def dep_closure(features: list[str]) -> int | None:
    args = ["tree", "-e", "normal", "--offline", "--prefix", "none"]
    if features:
        args += ["--no-default-features", "--features", ",".join(features)]
    out = cargo(*args)
    names = set()
    for line in out.splitlines():
        name = line.split(" (")[0].strip().split()[0] if line.strip() else ""
        if name:
            names.add(name)
    return len(names) or None


def test_count() -> int | None:
    if not shutil.which("cargo-nextest"):
        return None
    out = cargo("nextest", "list", "--offline", "--run-ignored", "all")
    return sum(1 for line in out.splitlines() if "::" in line) or None


def minimal_binary() -> dict | None:
    """Size of `pir-minimal`, when it has been built.

    Optional on purpose: it is a separate `--no-default-features` build, and
    requiring it would make the common `cargo build --release --bin pir` path
    fail the script. The two are the same `[profile.release]`, so the pair is
    the honest "zero-feature vs full" comparison — unlike the table rows that
    mix profiles.
    """
    exe = binary_path("pir-minimal")
    if not exe.exists():
        return None
    size = exe.stat().st_size
    return {"bytes": size, "human": human(size)}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--json", action="store_true", help="emit JSON for site generation")
    parser.add_argument("--runs", type=int, default=25, help="version-spawn samples")
    args = parser.parse_args()

    exe = binary_path()
    if not exe.exists():
        print(f"missing {exe}; run `cargo build --release --bin pir` first", file=sys.stderr)
        return 2

    facts = {
        "measured_at": time.strftime("%Y-%m-%d"),
        "machine": {
            "os": platform.system(),
            "arch": platform.machine(),
            "cores": os.cpu_count(),
        },
        "binary": {
            "bytes": exe.stat().st_size,
            "human": human(exe.stat().st_size),
        },
        "binary_minimal": minimal_binary(),
        "version": time_version(exe, args.runs),
        "deps": {
            "default": dep_closure([]),
            "sdk": dep_closure(["sdk"]),
        },
        "tests": test_count(),
        "not_measured": {
            "upstream": "the pi/npm package is not vendored here; a timing of a "
            "checkout outside this build would not be reproducible",
        },
    }

    if args.json:
        print(json.dumps(facts, indent=2))
        return 0

    print(f"measured {facts['measured_at']} on {facts['machine']['os']}/{facts['machine']['arch']} "
          f"({facts['machine']['cores']} cores)")
    print(f"  binary      {facts['binary']['human']} ({facts['binary']['bytes']:,} bytes)")
    if facts["binary_minimal"]:
        minimal = facts["binary_minimal"]
        print(f"  minimal     {minimal['human']} ({minimal['bytes']:,} bytes, pir-minimal)")
    else:
        print("  minimal     (pir-minimal not built; "
              "cargo build --release --no-default-features --bin pir-minimal)")
    print(f"  --version   {facts['version']['median_ms']} ms median "
          f"[{facts['version']['min_ms']}-{facts['version']['max_ms']}] over {facts['version']['runs']} runs")
    print(f"  deps normal {facts['deps']['default']}")
    print(f"  deps sdk    {facts['deps']['sdk']}")
    print(f"  tests       {facts['tests'] or 'nextest not installed'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())