#!/usr/bin/env python3
"""Bump the single workspace version in every place that spells it out.

The workspace keeps the version in one inherited field
(`[workspace.package] version`) plus the `[workspace.dependencies]` aliases,
which cargo requires to spell `version` literally. Everything else derives
from those two, so a release bump is:

    python -I scripts/bump_version.py 0.3.5
    python -I scripts/bump_version.py 0.3.5 --check   # verify, no writes

Then update `.migration-info`'s `pir_version`, the CHANGELOG heading, and the
README's current-version sentence (this script does all three).

Exit codes: 0 = done/already current, 1 = mismatch found with --check,
2 = bad usage or a manifest that does not match the expected shape.
"""
from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SEMVER = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z][0-9A-Za-z.-]*)?$")

# Files that spell the version, and the pattern that anchors it. Each pattern
# is anchored to its own section/shape so a stray "0.3.4" in prose cannot be
# rewritten by accident.
TARGETS = [
    # [workspace.package] version, the inherited single source of truth.
    (ROOT / "Cargo.toml", re.compile(r'(?m)^(version = ")(?P<v>[^"]+)(")$')),
    # [workspace.dependencies] aliases: cargo needs the literal version here.
    (ROOT / "Cargo.toml", re.compile(r'(?m)^(pir-[a-z0-9-]+ = \{ path = "[^"]+", version = ")(?P<v>[^"]+)(")')),
    (ROOT / ".migration-info", re.compile(r'(?m)^(pir_version=)(?P<v>.+)$')),
    # CHANGELOG heading for the in-progress release.
    (ROOT / "CHANGELOG.md", re.compile(r'(?m)^(## )(?P<v>[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?)( \(unreleased\))$')),
]

README_CURRENT = re.compile(r'(?m)^(?P<v>[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?)(?=\. End-to-end functional)')
README_DEPEND = re.compile(r'(?m)^(pir-sdk = \{ version = ")(?P<v>[^"]+)(")')


def main(argv: list[str]) -> int:
    args = [a for a in argv[1:] if a != "--check"]
    check_only = "--check" in argv[1:]
    if len(args) != 1 or not SEMVER.match(args[0]):
        print("usage: bump_version.py <x.y.z[-pre]> [--check]", file=sys.stderr)
        return 2
    new = args[0]

    # Every version currently on disk. A workspace where two targets disagree
    # is broken before this script runs; report it rather than pick one.
    seen: dict[Path, set[str]] = {}
    edits: list[tuple[Path, re.Pattern, str]] = []

    for path, pattern in TARGETS:
        if not path.exists():
            continue
        text = path.read_text(encoding="utf-8")
        found = {m.group("v") for m in pattern.finditer(text)}
        if found:
            seen.setdefault(path, set()).update(found)
            edits.append((path, pattern, text))

    if not seen:
        print("no version targets found; refusing to guess", file=sys.stderr)
        return 2
    versions = set().union(*seen.values())
    if len(versions) > 1:
        print("manifests disagree on the version:", file=sys.stderr)
        for path, found in seen.items():
            print(f"  {path.relative_to(ROOT)}: {sorted(found)}", file=sys.stderr)
        return 2
    current = versions.pop()

    if current == new:
        print(f"already {new}")
        return 0
    if check_only:
        print(f"MISMATCH: expected {new}, found {current}", file=sys.stderr)
        return 1

    # rewrite the anchored groups, keeping everything around them byte-exact
    by_path: dict[Path, list[tuple[re.Pattern, str]]] = {}
    for path, pattern, text in edits:
        by_path.setdefault(path, []).append((pattern, text))

    written = set()
    for path, patterns in by_path.items():
        text = patterns[0][1]
        try:
            raw = path.read_bytes().decode("utf-8")
        except UnicodeDecodeError:
            raw = text
        for pattern, _ in patterns:
            raw = pattern.sub(lambda m: m.group(1) + new + m.group(3) if m.lastindex == 3 else m.group(1) + new, raw)
        path.write_bytes(raw.encode("utf-8"))
        written.add(path)

    # README prose: the "Status" sentence opens with the version, and the
    # copy-paste dependency snippet pins it.
    readme = ROOT / "README.md"
    if readme.exists():
        text = readme.read_bytes().decode("utf-8")
        new_text = README_CURRENT.sub(lambda m: new, text)
        new_text = README_DEPEND.sub(lambda m: m.group(1) + new + m.group(3), new_text)
        if new_text != text:
            readme.write_bytes(new_text.encode("utf-8"))
            written.add(readme)

    for path in sorted(written):
        print(f"updated {path.relative_to(ROOT)}")
    print(f"{current} -> {new}")
    print("next: regenerate Cargo.lock (`cargo metadata`) and review the CHANGELOG heading")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))