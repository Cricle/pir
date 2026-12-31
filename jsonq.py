#!/usr/bin/env python3
"""jsonq - select a value from a JSON document by dot path.

Usage:
    python jsonq.py <file.json> <dot.path>

Path syntax:
    a.b.c       nested object keys
    a.items.0   array index (also accepts negative indexes, e.g. -1)

Exit codes:
    0  success (value printed to stdout as JSON, or as a bare scalar)
    2  missing file, invalid JSON, or missing path
"""

from __future__ import annotations

import json
import sys
from typing import Any

EXIT_USAGE = 2


class PathError(Exception):
    """Raised when a dot path cannot be resolved against the document."""


def load_json(filename: str) -> Any:
    try:
        with open(filename, "r", encoding="utf-8") as handle:
            return json.load(handle)
    except FileNotFoundError:
        raise FileNotFoundError(f"jsonq: file not found: {filename}") from None
    except IsADirectoryError:
        raise FileNotFoundError(f"jsonq: not a file: {filename}") from None
    except PermissionError:
        raise FileNotFoundError(f"jsonq: permission denied: {filename}") from None
    except json.JSONDecodeError as exc:
        raise ValueError(
            f"jsonq: invalid JSON in {filename} "
            f"(line {exc.lineno}, column {exc.colno}): {exc.msg}"
        ) from None
    except UnicodeDecodeError as exc:
        raise ValueError(f"jsonq: {filename} is not valid UTF-8: {exc}") from None


def parse_path(path: str) -> list[str]:
    if path == "":
        raise PathError("jsonq: empty path")
    segments = path.split(".")
    for segment in segments:
        if segment == "":
            raise PathError(f"jsonq: malformed path (empty segment): {path!r}")
    return segments


def resolve(document: Any, segments: list[str]) -> Any:
    current = document
    walked: list[str] = []
    for segment in segments:
        if isinstance(current, dict):
            if segment not in current:
                location = ".".join(walked) or "<root>"
                raise PathError(
                    f"jsonq: key {segment!r} not found in object at {location!r}"
                )
            current = current[segment]
        elif isinstance(current, list):
            try:
                index = int(segment, 10)
            except ValueError:
                location = ".".join(walked) or "<root>"
                raise PathError(
                    f"jsonq: {segment!r} is not a valid array index "
                    f"for array at {location!r}"
                ) from None
            if not -len(current) <= index < len(current):
                location = ".".join(walked) or "<root>"
                raise PathError(
                    f"jsonq: index {index} out of range (length {len(current)}) "
                    f"for array at {location!r}"
                )
            current = current[index]
        else:
            location = ".".join(walked) or "<root>"
            raise PathError(
                f"jsonq: cannot descend into {segment!r}: value at {location!r} "
                f"is {type(current).__name__}, not an object or array"
            )
        walked.append(segment)
    return current


def format_value(value: Any) -> str:
    if isinstance(value, str):
        return value
    if value is True:
        return "true"
    if value is False:
        return "false"
    if value is None:
        return "null"
    if isinstance(value, (int, float)):
        return json.dumps(value)
    return json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True)


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    if len(args) != 2:
        print(
            "usage: python jsonq.py <file.json> <dot.path>",
            file=sys.stderr,
        )
        return EXIT_USAGE

    filename, path = args
    try:
        document = load_json(filename)
        segments = parse_path(path)
        value = resolve(document, segments)
    except (FileNotFoundError, ValueError, PathError) as exc:
        print(str(exc), file=sys.stderr)
        return EXIT_USAGE

    print(format_value(value))
    return 0


if __name__ == "__main__":
    sys.exit(main())
