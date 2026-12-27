#!/usr/bin/env python3
"""Check the phone PWA's module graph without a JS runtime.

Run from the repository root:

    python -I scripts/check_pwa.py

There is no node, deno or bun on the build hosts, and the PWA is plain ES modules
with no bundler — so the two failures a bundler would normally catch go
unchecked: an import of a symbol the target file does not export (a runtime
`SyntaxError` at module link time), and a bracket left unbalanced by a
hand-edited patch. This script covers both:

  1. every `import {a, b} from "./x.js"` names a symbol the target exports, and
     every relative import path resolves to a file that exists;
  2. every module's braces, brackets and parens balance, using a tokenizer that
     understands regex literals, strings and `${...}` template expressions.

Neither check is a parser, and both are deliberately conservative: they can miss
a mistake (an unbalanced file that still parses, a symbol used but never
imported), but they do not invent failures on valid code. What they do catch is
the realistic one — a patch applied by hand that truncates a block or renames an
export.

Exit status is 1 on any finding, 0 when clean.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

APP = Path(__file__).resolve().parent.parent / "clients" / "pi-phone-pwa" / "app"

PAIRS = {"{": "}", "[": "]", "(": ")"}
OPENERS = set(PAIRS)
CLOSERS = set(PAIRS.values())

# A `/` after one of these tokens starts a regex literal, not a division.
REGEX_AFTER_PUNCT = set("(,=:[!&|?;{}<>+-*%~^")
REGEX_AFTER_KEYWORD = {
    "return",
    "typeof",
    "case",
    "do",
    "else",
    "in",
    "instanceof",
    "new",
    "delete",
    "void",
    "throw",
    "yield",
    "await",
}
IDENT_CHARS = set(
    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_$"
)

IMPORT_BLOCK = re.compile(
    r"^import\s+(?:\{([^}]*)\}|\*\s+as\s+(\w+)|(\w+))?\s*from\s*[\"']([^\"']+)[\"']",
    re.M,
)
EXPORT_DECL = re.compile(
    r"^export\s+(?:async\s+)?(?:function\*?|const|let|var|class)\s+(\w+)", re.M
)
EXPORT_LIST = re.compile(r"^export\s*\{([^}]*)\}", re.M)

findings: list[str] = []


class Unbalanced(Exception):
    pass


class Scanner:
    """Bracket balance only, with regex/string/template awareness.

    A template literal's `${ ... }` holds code whose braces balance within
    themselves, so they are scanned in a local scope and never pushed onto the
    outer stack. Counting them in both places is what makes a correct file look
    broken.
    """

    def __init__(self, source: str, name: str) -> None:
        self.source = source
        self.name = name
        self.index = 0
        self.line = 1
        self.stack: list[tuple[str, int]] = []
        self.prev_kind = "none"
        self.prev_text = ""

    def fail(self, message: str) -> None:
        raise Unbalanced(f"{self.name}:{self.line}: {message}")

    def advance(self, count: int = 1) -> None:
        self.line += self.source[self.index : self.index + count].count("\n")
        self.index += count

    def regex_allowed(self) -> bool:
        if self.prev_kind == "punct":
            return self.prev_text in REGEX_AFTER_PUNCT
        if self.prev_kind == "keyword":
            return self.prev_text in REGEX_AFTER_KEYWORD
        return self.prev_kind == "none"

    def skip_string(self) -> None:
        quote = self.source[self.index]
        start_line = self.line
        self.advance()
        while self.index < len(self.source):
            char = self.source[self.index]
            if char == "\\":
                self.advance(2)
                continue
            if char == quote:
                self.advance()
                return
            self.advance()
        raise Unbalanced(f"{self.name}:{start_line}: unterminated string")

    def skip_template(self) -> None:
        start_line = self.line
        self.advance()
        while self.index < len(self.source):
            char = self.source[self.index]
            if char == "\\":
                self.advance(2)
                continue
            if char == "`":
                self.advance()
                return
            if self.source[self.index : self.index + 2] == "${":
                self.advance(2)
                self.skip_template_expression()
                continue
            self.advance()
        raise Unbalanced(f"{self.name}:{start_line}: unterminated template literal")

    def skip_template_expression(self) -> None:
        depth = 1
        start_line = self.line
        while self.index < len(self.source):
            char = self.source[self.index]
            if char == "\\":
                self.advance(2)
                continue
            if char in "\"'":
                self.skip_string()
                continue
            if char == "`":
                self.skip_template()
                continue
            if self.source[self.index : self.index + 2] == "//":
                while (
                    self.index < len(self.source)
                    and self.source[self.index] != "\n"
                ):
                    self.advance()
                continue
            if self.source[self.index : self.index + 2] == "/*":
                end = self.source.find("*/", self.index + 2)
                if end < 0:
                    self.fail("unterminated block comment")
                self.advance(end + 2 - self.index)
                continue
            if char == "{":
                depth += 1
            elif char == "}":
                depth -= 1
                if depth == 0:
                    self.advance()
                    return
            self.advance()
        raise Unbalanced(f"{self.name}:{start_line}: unterminated `${{` expression")

    def skip_regex(self) -> None:
        start_line = self.line
        self.advance()
        in_class = False
        while self.index < len(self.source):
            char = self.source[self.index]
            if char == "\\":
                self.advance(2)
                continue
            if char == "\n":
                self.fail(f"unterminated regex started on line {start_line}")
            if char == "[":
                in_class = True
            elif char == "]":
                in_class = False
            elif char == "/" and not in_class:
                self.advance()
                while (
                    self.index < len(self.source)
                    and self.source[self.index] in IDENT_CHARS
                ):
                    self.advance()
                return
            self.advance()
        raise Unbalanced(f"{self.name}:{start_line}: unterminated regex")

    def run(self) -> None:
        while self.index < len(self.source):
            char = self.source[self.index]

            if char.isspace():
                self.advance()
                continue
            if self.source[self.index : self.index + 2] == "//":
                while (
                    self.index < len(self.source)
                    and self.source[self.index] != "\n"
                ):
                    self.advance()
                continue
            if self.source[self.index : self.index + 2] == "/*":
                end = self.source.find("*/", self.index + 2)
                if end < 0:
                    self.fail("unterminated block comment")
                self.advance(end + 2 - self.index)
                continue

            if char in "\"'":
                self.skip_string()
                self.prev_kind, self.prev_text = "value", "<string>"
                continue
            if char == "`":
                self.skip_template()
                self.prev_kind, self.prev_text = "value", "<template>"
                continue
            if char == "/" and self.regex_allowed():
                self.skip_regex()
                self.prev_kind, self.prev_text = "value", "<regex>"
                continue

            if char in IDENT_CHARS:
                start = self.index
                while (
                    self.index < len(self.source)
                    and self.source[self.index] in IDENT_CHARS
                ):
                    self.advance()
                word = self.source[start : self.index]
                self.prev_kind = (
                    "keyword" if word in REGEX_AFTER_KEYWORD else "value"
                )
                self.prev_text = word
                continue

            if char in OPENERS:
                self.stack.append((char, self.line))
                self.prev_kind, self.prev_text = "punct", char
                self.advance()
                continue
            if char in CLOSERS:
                if not self.stack:
                    self.fail(f"unmatched `{char}`")
                opener, opened_at = self.stack.pop()
                if PAIRS[opener] != char:
                    self.fail(
                        f"`{opener}` from line {opened_at} closed by `{char}`"
                    )
                self.prev_kind, self.prev_text = "value", char
                self.advance()
                continue

            self.prev_kind, self.prev_text = "punct", char
            self.advance()

        if self.stack:
            opener, opened_at = self.stack[-1]
            raise Unbalanced(f"{self.name}: unclosed `{opener}` from line {opened_at}")


def exports_of(path: Path) -> set[str]:
    source = path.read_text(encoding="utf-8")
    names = set(EXPORT_DECL.findall(source))
    for block in EXPORT_LIST.findall(source):
        for entry in block.split(","):
            entry = entry.strip()
            if not entry:
                continue
            # `a as b` exports `b`; `a` and `b` are both fine to import.
            names.add(re.split(r"\s+as\s+", entry)[-1].strip())
    if "export default" in source:
        names.add("default")
    return names


def check_imports(source_path: Path, cache: dict[Path, set[str]]) -> None:
    source = source_path.read_text(encoding="utf-8")
    for named, star, default, target in IMPORT_BLOCK.findall(source):
        if not target.startswith("."):
            continue  # bare specifier: nothing local to resolve
        resolved = (source_path.parent / target).resolve()
        if not resolved.is_file():
            findings.append(f"{source_path.name}: missing module {target}")
            continue
        if star or default:
            continue
        if resolved not in cache:
            cache[resolved] = exports_of(resolved)
        available = cache[resolved]
        for entry in named.split(","):
            entry = entry.strip()
            if not entry:
                continue
            exported = re.split(r"\s+as\s+", entry)[0].strip()
            imported = re.split(r"\s+as\s+", entry)[-1].strip()
            if exported not in available:
                findings.append(
                    f"{source_path.name}: imports `{imported}` from {target}, "
                    f"which does not export it"
                )


def main() -> int:
    if not APP.is_dir():
        print(f"FAIL pwa directory not found: {APP}")
        return 1

    modules = sorted(APP.glob("*.js"))
    cache: dict[Path, set[str]] = {}
    for path in modules:
        check_imports(path, cache)
        try:
            Scanner(path.read_text(encoding="utf-8"), path.name).run()
        except Unbalanced as finding:
            findings.append(str(finding))

    check_html_and_sw()

    if findings:
        for finding in findings:
            print(f"FAIL {finding}")
        print(f"\n{len(findings)} finding(s) across {len(modules)} modules")
        return 1
    print(f"pwa check: OK ({len(modules)} modules, {len(cache)} imports resolved)")
    return 0


ROOT = APP.parent
SW = ROOT / "sw.js"
INDEX = ROOT / "index.html"


def check_html_and_sw() -> None:
    """Check the shell inventory the JS-only graph check cannot see.

    include_dir! serves whatever is on disk, so a missing precache entry or a
    typo in a module preload only shows up as a broken cold load in the browser.
    """
    if not SW.is_file() or not INDEX.is_file():
        findings.append("missing sw.js or index.html")
        return
    sw_source = SW.read_text(encoding="utf-8")
    index_source = INDEX.read_text(encoding="utf-8")

    for asset in re.findall(r'^\s*"(/[^"]+)",\s*$', sw_source, re.M):
        cleaned = asset.split("?", 1)[0]
        target = INDEX if cleaned == "/" else ROOT / cleaned.lstrip("/")
        if not target.is_file():
            findings.append(f"sw.js precaches missing asset {asset}")

    for attr in ("src", "href"):
        for value in re.findall(rf'\b{attr}="([^"]+)"', index_source):
            if value.startswith(("http://", "https://", "//", "#", "data:")):
                continue
            cleaned = value.split("?", 1)[0].split("#", 1)[0]
            if not cleaned:
                continue
            target = ROOT / cleaned.lstrip("./")
            if not target.is_file():
                findings.append(f"index.html references missing file {value}")

    ids = re.findall(r'\bid="([^"]+)"', index_source)
    duplicates = sorted({value for value in ids if ids.count(value) > 1})
    for value in duplicates:
        findings.append(f"index.html has duplicate id {value!r}")


if __name__ == "__main__":
    sys.exit(main())
