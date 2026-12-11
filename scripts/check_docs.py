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
  6. every top-level CLI subcommand appears in cli.md;
  7. the Chinese handbook does not silently lose pages the English one has:
     a page paired as `docs/x.md` + `docs/zh/x.md` must have the same set of
     table links that the site nav can turn into slugs, and every
     `PI_*`/`PIR_*` row in environment-variables.md must appear in the zh page;
  8. the site's offline fallback (`SITE_INFO_FALLBACK`) quotes the same version
     and catalog counts the crates do — it is only shown when the server is
     down, which is exactly when nobody notices it drifting.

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


# Pages that are deliberately English-only. The zh handbook states this
# explicitly (`docs/zh/README.md`), and `docs/hooks.md`'s value is its
# machine-checked row-per-event matrix, which a translation would only be able
# to rot. Listing them here keeps the parity check meaningful: a page not in
# this set that gains no zh twin is a gap, not a decision.
ENGLISH_ONLY_PAGES = {
    "hooks.md",
}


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


def nav_targets(path: Path) -> set[str]:
    """Every `.md` row target on a page, whether the nav can slug it or not.

    `site/server/src/nav.rs::slug_from_link` rejects any target with a path
    separator or `..`, so a `../hooks.md` row is a real working link the sidebar
    cannot list. Parity must tolerate that spelling (an English-only page is
    linked across the tree), so this compares which pages a row *names* instead
    of which slugs the nav would derive.
    """
    targets: set[str] = set()
    for match in re.finditer(r"\|[^|\n]*\[[^]]+\]\(([^)]+)[^)\n]*\)", read(path)):
        target = match.group(1).split("#")[0].strip()
        if not target.endswith(".md"):
            continue
        targets.add(Path(target).name)
    return targets


def gfm_slug(heading: str) -> str:
    """GitHub's heading→anchor rule, near enough for our own pages.

    Lowercase, drop everything that is not alphanumeric/space/hyphen/CJK, then
    turn runs of spaces into hyphens. `## Verification floor (`--check`)`
    becomes `verification-floor---check`: the dropped backtick and parens leave
    the three spaces around `--check` to collapse into three hyphens, which is
    exactly the anchor a reader clicking through gets.
    """
    lowered = heading.strip().lower()
    kept = "".join(c for c in lowered if c.isalnum() or c in " -_")
    return kept.replace(" ", "-")


def anchors(path: Path) -> set[str]:
    found: set[str] = set()
    for line in read(path).splitlines():
        if line.startswith("#"):
            text = line.lstrip("#").strip()
            found.add(gfm_slug(text))
    return found


def check_anchors() -> None:
    """A `page.md#fragment` whose page has no such heading is a dead jump.

    `check_links` strips the fragment, so a renamed heading silently turns every
    cross-reference into a link that scrolls to the top. That is how
    `#verification-floor-check` survived the rename to
    `## Verification floor (`--check`)`, and how the zh page kept pointing at an
    English-only `#plan-of-record` anchor.
    """
    paths = list(DOCS.rglob("*.md"))
    for name in ("README.md", "RESULTS.md", "MAPPING.md"):
        candidate = ROOT / name
        if candidate.exists():
            paths.append(candidate)
    cache: dict[Path, set[str]] = {}
    for path in paths:
        for match in re.finditer(r"\]\(([^)\s]+\.md)#([^)\s]+)\)", read(path)):
            target, fragment = match.group(1), match.group(2)
            if target.startswith(("http://", "https://")):
                continue
            resolved = (path.parent / target).resolve()
            if not resolved.exists():
                continue  # reported by check_links
            if resolved not in cache:
                cache[resolved] = anchors(resolved)
            if fragment not in cache[resolved]:
                findings.append(
                    f"dead anchor: {path.relative_to(ROOT)} -> {target}#{fragment} "
                    f"(no such heading)"
                )


def section_titles(path: Path) -> list[str]:
    """`##`/`###` headings in order, for a coarse structural comparison."""
    titles: list[str] = []
    for line in read(path).splitlines():
        if line.startswith("## ") or line.startswith("### "):
            titles.append(line.strip())
    return titles


def check_zh_parity() -> None:
    zh_dir = DOCS / "zh"
    if not zh_dir.is_dir():
        return
    for page in sorted(DOCS.glob("*.md")):
        twin = zh_dir / page.name
        if not twin.exists():
            if page.name not in ENGLISH_ONLY_PAGES:
                findings.append(
                    f"zh parity: {page.relative_to(ROOT)} has no zh twin and is not in "
                    f"ENGLISH_ONLY_PAGES — translate it or record the decision"
                )
            continue
        if page.name in ENGLISH_ONLY_PAGES:
            findings.append(
                f"zh parity: {twin.relative_to(ROOT)} exists but {page.name} is listed as "
                f"English-only — drop the page from ENGLISH_ONLY_PAGES"
            )
        english, chinese = nav_targets(page), nav_targets(twin)
        for missing in sorted(english - chinese):
            findings.append(
                f"zh nav parity: {twin.relative_to(ROOT)} lacks the '{missing}' row "
                f"that {page.relative_to(ROOT)} has"
            )

        # A section present in English and absent from Chinese means the
        # translation silently stopped covering that topic — the image-generation
        # API table went missing from providers.md this way. Every paired page
        # currently matches exactly, so the check is strict: any drift is a
        # partial translation, not an allowance to widen.
        english_sections = len(section_titles(page))
        chinese_count = len(section_titles(twin))
        if english_sections != chinese_count:
            findings.append(
                f"zh structure: {twin.relative_to(ROOT)} has {chinese_count} sections, "
                f"{page.relative_to(ROOT)} has {english_sections} — "
                f"a section was added to one side only"
            )

    # Environment variables: a name absent from the zh page is a reader
    # following a translated table that silently stops covering it.
    zh_env = zh_dir / "environment-variables.md"
    if zh_env.exists():
        chinese = read(zh_env)
        for name in sorted(set(re.findall(r"`((?:PI|PIR)_[A-Z0-9_]+)`", read(DOCS / "environment-variables.md")))):
            if name not in chinese:
                findings.append(f"zh environment-variables.md does not cover {name}")


def check_site_fallback() -> None:
    fallback = ROOT / "site" / "web" / "src" / "types" / "doc.ts"
    if not fallback.exists():
        return
    text = read(fallback)
    version = re.search(r"^\s*version:\s*'([^']+)'", text, re.M)
    cargo = re.search(r'^version\s*=\s*"([^"]+)"', read(ROOT / "Cargo.toml"), re.M)
    if version and cargo and version.group(1) != cargo.group(1):
        findings.append(
            f"site fallback version {version.group(1)} != workspace {cargo.group(1)}"
        )
    models = re.search(r"models:\s*(\d+)", text)
    pinned = re.search(r"total_models,\s*(\d+)", read(ROOT / "tests" / "suites" / "ai_catalog_full_w10.rs"))
    if models and pinned and models.group(1) != pinned.group(1):
        findings.append(
            f"site fallback catalog models {models.group(1)} != pinned {pinned.group(1)}"
        )


# The current handbook is rendered by the site server and served to visitors, so
# a page may not carry the machine a run happened on. The frames quoted in
# `field-verification.md` are copied out of a real terminal, and that terminal's
# provenance row holds an absolute path — including the session directory, whose
# name encodes the checkout path (`--C--wp-empt…`). One reached publication.
#
# `docs/archive/` is deliberately exempt: it is historical material, declares
# itself "not checked for accuracy" in the index, and legitimately quotes paths
# as examples — a case-sensitivity entry reads `` `c:\proj` vs `C:\Proj` ``, and
# an RPC sample carries `"/Users/me/work"`. Making the gate fire on those would
# force edits to recorded history to satisfy a lint.
PRIVATE_PATH_MARKERS = ("C:\\", "\\\\?\\", "AppData")


def check_private_paths() -> None:
    for lang_root in (DOCS, DOCS / "zh"):
        for page in sorted(lang_root.glob("*.md")):
            text = read(page)
            hits = [marker for marker in PRIVATE_PATH_MARKERS if marker in text]
            if hits:
                findings.append(
                    f"{page.relative_to(ROOT)} publishes machine-local paths "
                    f"({', '.join(hits)}); replace them with a placeholder"
                )


def main() -> int:
    check_links()
    check_settings()
    check_env()
    check_protocol()
    check_catalog()
    check_cli()
    check_anchors()
    check_zh_parity()
    check_site_fallback()
    check_private_paths()
    if findings:
        for finding in findings:
            print(f"FAIL {finding}")
        print(f"\n{len(findings)} finding(s)")
        return 1
    print("docs check: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
