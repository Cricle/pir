#!/usr/bin/env python3
"""Check the handbook against the code and itself.

Run from the repository root:

    python -I scripts/check_docs.py

Checks:
  1. every relative `.md` link in docs/ and the root markdown resolves;
  2. every `settings.schema.json` top-level key is documented in settings.md;
  3. every `PI_*`/`PIR_*` string literal in crates/ and src/ is documented in
     environment-variables.md (internal/test-only names are allowlisted);
  4. the protocol version quoted in docs matches PROTOCOL_VERSION;
  5. the catalog counts quoted in docs match the pinned test;
  6. every top-level CLI subcommand appears in cli.md.

Exit status is 1 on any finding, 0 when clean.
"""

from __future__ import annotations

import json
import os
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DOCS = ROOT / "docs"

# Variables set by pir for its children, or used only by tests/diagnostics.
INTERNAL_ENV = {
    "PIR_BIN",
    "PIR_CHECK",
    "PIR_NODE_SHIM",
    "PIR_SESSION_FILE",
    "PIR_SUBAGENT_API_KEY",
    "PIR_SUBAGENT_DEPTH",
    "PI_CODING_AGENT",
    "PI_SESSION_FILE",
    "PI_SESSION_ID",
    "PI_PHONE_CHILD",
    "PI_TUI_WRITE_LOG",
    "PIR_MMAP_LEG",
    "PIR_MMAP_REPEAT",
}

findings: list[str] = []


def read(path: Path) -> str:
    return path.read_text(encoding="utf-8")


def check_links() -> None:
    paths = list(DOCS.rglob("*.md"))
    for name in ("README.md", "RESULTS.md", "MAPPING.md"):
        path = ROOT / name
        if path.exists():
            paths.append(path)
    for path in paths:
        for match in re.finditer(r"\]\(([^)#]+\.md)(?:#[^)]*)?\)", read(path)):
            target = match.group(1)
            if target.startswith(("http://", "https://")):
                continue
            resolved = (path.parent / target).resolve()
            if not resolved.exists():
                findings.append(f"broken link: {path.relative_to(ROOT)} -> {target}")


def check_settings() -> None:
    schema = json.loads(read(ROOT / "schemas" / "settings.schema.json"))
    keys = set(schema.get("properties", {}))
    documented = read(DOCS / "settings.md")
    for key in sorted(keys):
        if key == "$schema":
            continue
        if key not in documented:
            findings.append(f"settings key not documented: {key}")


def check_env() -> None:
    found: set[str] = set()
    for base in (ROOT / "crates", ROOT / "src"):
        for path in base.rglob("*.rs"):
            try:
                text = read(path)
            except OSError:
                continue
            found.update(re.findall(r'"((?:PI|PIR)_[A-Z0-9_]+)"', text))
    documented = read(DOCS / "environment-variables.md")
    for name in sorted(found - INTERNAL_ENV):
        if name not in documented:
            findings.append(f"environment variable not documented: {name}")


def check_protocol() -> None:
    source = read(ROOT / "crates" / "pir-protocol" / "src" / "schemas" / "mod.rs")
    match = re.search(r"PROTOCOL_VERSION:\s*i64\s*=\s*(\d+)", source)
    if not match:
        findings.append("could not read PROTOCOL_VERSION")
        return
    version = match.group(1)
    for page in ("remote.md", "getting-started.md", "sessions-and-jobs.md"):
        text = read(DOCS / page)
        quoted = set(re.findall(r"protocol(?: version)?\s*(\d+)", text, re.I))
        quoted.update(re.findall(r"协议版本（(\d+)）", text))
        for value in quoted:
            if value != version:
                findings.append(f"{page}: protocol version {value} != {version}")


def check_catalog() -> None:
    test = read(ROOT / "tests" / "suites" / "ai_catalog_full_w10.rs")
    models = re.search(r"total_models,\s*(\d+)", test)
    text = read(DOCS / "providers.md")
    if models and f"{int(models.group(1)):,}" not in text and models.group(1) not in text:
        findings.append(f"providers.md does not quote the {models.group(1)} model count")
    providers = len(list((ROOT / "crates" / "pir-core" / "src" / "ai" / "providers" / "catalog").glob("*.json")))
    if providers and f"{providers} provider" not in text and f"{providers}-provider" not in text:
        findings.append(f"providers.md does not quote the {providers} provider count")


def cli_variants() -> list[str]:
    source = read(ROOT / "crates" / "pir-core" / "src" / "coding_agent" / "cli.rs")
    start = source.find("pub enum Command {")
    if start < 0:
        return []
    depth = 0
    end = start
    for index in range(start, len(source)):
        char = source[index]
        if char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
            if depth == 0:
                end = index
                break
    body = source[start:end]
    return re.findall(r"^\s{4}([A-Z][A-Za-z0-9]*)\s*(?:\{|,)", body, re.M)


def check_cli() -> None:
    text = read(DOCS / "cli.md").lower()
    for variant in cli_variants():
        word = variant.lower()
        # Aliases and host spellings are covered by their sibling rows.
        if word in {"uninstall", "interactive"}:
            continue
        if word not in text:
            findings.append(f"CLI subcommand not documented: {word}")


def main() -> int:
    check_links()
    check_settings()
    check_env()
    check_protocol()
    check_catalog()
    check_cli()
    if findings:
        for finding in findings:
            print(f"FAIL {finding}")
        print(f"\n{len(findings)} finding(s)")
        return 1
    print("docs check: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
