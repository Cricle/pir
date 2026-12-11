#!/usr/bin/env python3
"""Check the site's derived navigation and source shape without node.

Run from the repository root:

    python -I scripts/check_site.py

The site has two things no compiler covers here:

  1. **Navigation.** The sidebar is *parsed* from `docs/README.md` (English) and
     `docs/zh/README.md` (Chinese) by `site/server/src/nav.rs::parse`, which has
     no tests. So the markdown index is the information architecture, and a
     re-layered index is only correct if that parser still groups it sensibly.
     This replays the parser's rules against both trees and prints the groups it
     derives, then checks the landing page's `DocsLayers.vue` names the same
     layers — the homepage is a second copy of that structure and can drift.

  2. **Source balance.** There is no node on the build hosts and the site build
     is not in CI, so a truncated hand edit to a `.ts`/`.vue` file is otherwise
     unverified. This checks brace/paren/bracket balance with strings, template
     literals and comments stripped, and the `<script>` block for `.vue`. It is a
     smoke test for "did I truncate an edit", not a type checker.

Exit status is 1 on any finding, 0 when clean.
"""

from __future__ import annotations

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LAYERS_VUE = ROOT / "site" / "web" / "src" / "components" / "home" / "DocsLayers.vue"

HEADERS = {"Page", "Contents", "页面", "内容", ""}
SEP_CHARS = set("-:")
STEM_CHARS = set(
    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_"
)

BALANCE_FILES = [
    "site/web/src/data/compare.ts",
    "site/web/src/data/field.ts",
    "site/web/src/data/field-copy.ts",
    "site/web/src/data/examples.ts",
    "site/web/src/components/home/DocsLayers.vue",
    "site/web/src/components/home/FieldEvidence.vue",
    "site/web/src/components/home/PerfCompare.vue",
    "site/web/src/views/DocsIndexView.vue",
    "site/web/src/views/HomeView.vue",
    "site/web/src/i18n/locales/en.ts",
    "site/web/src/i18n/locales/zh.ts",
    "site/web/src/types/doc.ts",
]
PAIRS = {"}": "{", "]": "[", ")": "("}

findings: list[str] = []


# --------------------------------------------------------------------------
# Navigation replay — mirrors site/server/src/nav.rs::parse
# --------------------------------------------------------------------------

def slug_from_link(target: str) -> str | None:
    path = target.split("#")[0].strip()
    if not path.endswith(".md"):
        return None
    stem = path[: -len(".md")]
    if not stem or "/" in stem or "\\" in stem or ".." in stem or stem.startswith("."):
        return None
    if all(char in STEM_CHARS for char in stem):
        return stem
    return None


def first_link(cell: str) -> str | None:
    open_at = cell.find("[")
    if open_at < 0:
        return None
    close_at = cell.find("]", open_at)
    if close_at < 0:
        return None
    rest = cell[close_at + 1 :].lstrip()
    if not rest.startswith("("):
        return None
    rest = rest[1:]
    end = rest.find(")")
    if end < 0:
        return None
    return rest[:end]


def parse(source: str) -> list[tuple[str, list[str]]]:
    groups: list[tuple[str, list[str]]] = []
    seen: list[str] = []
    current: list[str] | None = None
    in_table = False

    for line in source.splitlines():
        trimmed = line.strip()

        if trimmed.startswith("## "):
            if current and len(current) > 1:
                groups.append((current[0], current[1:]))
            current = [trimmed[3:].strip()]
            in_table = False
            continue

        if not trimmed.startswith("|"):
            in_table = False
            continue

        cells = [cell.strip() for cell in trimmed.strip("|").split("|")]
        is_separator = bool(cells) and all(
            cell and all(char in SEP_CHARS for char in cell) for cell in cells
        )
        is_header = bool(cells) and all(cell in HEADERS for cell in cells)
        if is_separator or is_header:
            in_table = True
            continue
        if not in_table:
            continue

        target = first_link(cells[0] if cells else "")
        if target is None:
            continue
        slug = slug_from_link(target)
        if slug is None or slug in seen:
            continue
        seen.append(slug)
        if current is not None:
            current.append(slug)

    if current and len(current) > 1:
        groups.append((current[0], current[1:]))
    return groups


def landing_layers() -> list[tuple[str, list[str]]]:
    source = LAYERS_VUE.read_text(encoding="utf-8")
    found: list[tuple[str, list[str]]] = []
    import re

    for match in re.finditer(r"\{ key: '(\w+)', slugs: \[([^\]]*)\]", source):
        slugs = re.findall(r"'([^']+)'", match.group(2))
        found.append((match.group(1), slugs))
    return found


def check_navigation() -> None:
    parsed: dict[str, list[tuple[str, list[str]]]] = {}
    for label, rel in (("en", "docs/README.md"), ("zh", "docs/zh/README.md")):
        groups = parse((ROOT / rel).read_text(encoding="utf-8"))
        parsed[label] = groups
        print(
            f"  {label}: {len(groups)} layers, "
            f"{sum(len(slugs) for _, slugs in groups)} pages"
        )

    if len(parsed["en"]) != len(parsed["zh"]):
        findings.append(
            f"nav: en has {len(parsed['en'])} layers, zh has {len(parsed['zh'])}"
        )
        return

    landing = landing_layers()
    if len(landing) != len(parsed["en"]):
        findings.append(
            f"landing page has {len(landing)} layers, index has {len(parsed['en'])}"
        )
        return

    for (title, slugs), (key, landing_slugs) in zip(parsed["en"], landing):
        missing = [slug for slug in slugs if slug not in landing_slugs]
        extra = [slug for slug in landing_slugs if slug not in slugs]
        if missing:
            findings.append(f"landing layer '{key}' ({title}) omits {missing}")
        if extra:
            findings.append(
                f"landing layer '{key}' ({title}) lists {extra}, not in the index"
            )


# --------------------------------------------------------------------------
# Source balance
# --------------------------------------------------------------------------

def strip(source: str) -> str:
    out: list[str] = []
    index = 0
    length = len(source)
    while index < length:
        char = source[index]
        pair = source[index : index + 2]
        if pair == "//":
            while index < length and source[index] != "\n":
                index += 1
        elif pair == "/*":
            end = source.find("*/", index + 2)
            index = length if end < 0 else end + 2
        elif char in "\"'`":
            quote = char
            index += 1
            while index < length:
                if source[index] == "\\":
                    index += 2
                    continue
                if source[index] == quote:
                    index += 1
                    break
                index += 1
        else:
            out.append(char)
            index += 1
    return "".join(out)


def check_balance() -> None:
    checked = 0
    for rel in BALANCE_FILES:
        path = ROOT / rel
        if not path.is_file():
            findings.append(f"site file missing: {rel}")
            continue
        code = strip(path.read_text(encoding="utf-8"))
        if path.suffix == ".vue":
            start = code.find("<script")
            end = code.find("</script>")
            if start >= 0 and end > start:
                code = code[start:end]
        depth = {"{": 0, "[": 0, "(": 0}
        for char in code:
            if char in depth:
                depth[char] += 1
            elif char in PAIRS:
                depth[PAIRS[char]] -= 1
                if depth[PAIRS[char]] < 0:
                    findings.append(f"{rel}: unmatched `{char}`")
                    break
        else:
            nonzero = {k: v for k, v in depth.items() if v}
            if nonzero:
                findings.append(f"{rel}: unbalanced {nonzero}")
        checked += 1
    print(f"  balance: {checked} files")


def check_field_facts() -> None:
    """The generated campaign JSON must match the campaign artefacts.

    `site/web/src/data/field-facts.json` is written by `scripts/perf/
    field_facts.py` from the campaign's own `report.json` / `qa-report.json` /
    session JSONL. If a campaign is re-run and the file is not regenerated, the
    site keeps quoting the previous run — exactly the kind of drift this whole
    file exists to catch. So this replays the generator's comparison, and a
    missing artefact tree (a fresh clone with no campaign) is not a failure.
    """
    import subprocess

    script = ROOT / "scripts" / "perf" / "field_facts.py"
    target = ROOT / "site" / "web" / "src" / "data" / "field-facts.json"
    if not script.is_file():
        findings.append("scripts/perf/field_facts.py is missing")
        return
    if not target.is_file():
        findings.append(f"{target.relative_to(ROOT)} is missing; run field_facts.py")
        return
    result = subprocess.run(
        ["python", "-I", str(script), "--check"],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    if result.returncode == 2:
        # No campaign artefacts on this checkout: nothing to compare, and the
        # site section renders nothing, so there is no claim to verify.
        print("  field facts: no campaign artefacts (skipped)")
        return
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip().splitlines()
        findings.append(detail[-1] if detail else "field facts are stale")
        return
    summary = result.stdout.strip().splitlines()
    print(f"  {summary[0] if summary else 'field facts: OK'}")
    check_field_facts_public()


# The fact file is served to every visitor, so it may not carry the machine it
# was produced on: absolute paths and branch names belong in the operator's
# terminal, not on the website. `field_facts.py` scrubs the rendered frames on
# the way out; this is the gate that proves the scrub ran, because a future
# frame format (a new status cell, a wider footer) could slip through the
# generator's patterns unnoticed.
PRIVATE_MARKERS = (
    "C:\\",
    "\\\\?\\",
    "/home/",
    "/Users/",
    "AppData",
    "USERPROFILE",
)


def check_field_facts_public() -> None:
    target = ROOT / "site" / "web" / "src" / "data" / "field-facts.json"
    if not target.is_file():
        return
    import json

    try:
        payload = target.read_text(encoding="utf-8")
    except OSError as error:
        findings.append(f"{target.relative_to(ROOT)}: {error}")
        return
    hits = [marker for marker in PRIVATE_MARKERS if marker in payload]
    if hits:
        findings.append(
            f"{target.relative_to(ROOT)} publishes machine-local data "
            f"({', '.join(hits)}); scrub it in scripts/perf/field_facts.py"
        )
        return
    try:
        data = json.loads(payload)
    except ValueError as error:
        findings.append(f"{target.relative_to(ROOT)}: invalid JSON ({error})")
        return
    # A rendered row must not read like a filesystem path even after scrubbing.
    for frame in data.get("frames") or []:
        for line in frame.get("lines") or []:
            if ":/" in line or "\\Users\\" in line:
                findings.append(
                    f"{target.relative_to(ROOT)} frame {frame.get('id')!r} "
                    "contains something shaped like a path"
                )
                return
    print("  field facts: no machine-local paths")


def main() -> int:
    print("site checks:")
    check_navigation()
    check_balance()
    check_field_facts()
    if findings:
        for finding in findings:
            print(f"FAIL {finding}")
        print(f"\n{len(findings)} finding(s)")
        return 1
    print("site check: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())