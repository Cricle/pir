# -*- coding: utf-8 -*-
# COMBINATION: the discovery surfaces in one session — `/help`, `/hotkeys`,
# `/mode --json`.
#
# These three are how a user learns what this build actually has. Each is
# assembled from live state, not a hardcoded list:
#   * `/help` lists the builtin command set plus the NATIVE plugin commands
#     (which is how `/plan` and `/check` were missing before);
#   * `/hotkeys` resolves every chord from the keybinding registry, including
#     the pir-only transcript chords and the new `alt+o` pager;
#   * `/mode --json` reports the registry with each definition's capabilities,
#     so a script can tell a read-only planner from a router.
NAME = "s74_discovery"
OFFLINE = True
TIMEOUT = 180
MOCK_SCRIPT = [
    {"text": "ok", "chunks": 3, "chunk_delay_ms": 60},
]
OPS = [
    ("wait_quiet", 4),
    ("log", "one turn so the native command snapshot has arrived"),
    ("send", b"hi\r"),
    ("wait", 2.5),
    ("wait_quiet", 3),
    ("send", b"/help\r"),
    ("wait", 1.5),
    ("snap", "s74_help"),
    ("send", b"\x03"),
    ("wait", 0.6),
    ("send", b"/hotkeys\r"),
    ("wait", 1.5),
    ("snap", "s74_hotkeys"),
    ("send", b"\x03"),
    ("wait", 0.6),
    ("send", b"/mode --json\r"),
    ("wait", 1.5),
    ("snap", "s74_json"),
]
CHECKS = [
    # `/help`: the builtin line keeps its shape, and the NATIVE line names the
    # plugin commands the old static list never carried.
    ("screen_contains", "s74_help", "Commands: /model /thinking /clear"),
    ("screen_contains", "s74_help", "Native:"),
    ("screen_contains", "s74_help", "/plan"),
    ("screen_contains", "s74_help", "/check"),
    ("screen_contains", "s74_help", "/foreman"),
    # `/hotkeys`: the new rows, resolved live.
    ("screen_contains", "s74_hotkeys", "alt+o"),
    ("screen_contains", "s74_hotkeys", "Page the last tool output"),
    ("screen_contains", "s74_hotkeys", "ctrl+x"),
    ("screen_contains", "s74_hotkeys", "ctrl+shift+s"),
    ("screen_contains", "s74_hotkeys", "Cycle main/subagent transcript"),
    # `/mode --json`: a parseable object with the registry's labels.
    ("screen_contains", "s74_json", '"mode"'),
    ("screen_contains", "s74_json", '"labels"'),
    ("screen_contains", "s74_json", '"definitions"'),
    ("restore_markers",),
]


def VERIFY(scen_dir):
    """The `/mode --json` payload parses and lists the builtin labels."""
    import glob
    import json
    import os
    import re

    candidates = glob.glob(os.path.join(scen_dir, "s74_json.screen.txt"))
    if not candidates:
        return {"mode_json": (False, "no s74_json screen")}
    text = open(candidates[0], encoding="utf-8").read()
    # The payload wraps across rows; join the JSON-ish span.
    start = text.find('{"mode"')
    if start < 0:
        start = text.find('{ "mode"')
    if start < 0:
        return {"mode_json": (False, "no JSON object on screen")}
    end = text.rfind("}")
    if end <= start:
        return {"mode_json": (False, "unterminated JSON object")}
    blob = text[start : end + 1]
    # Screen rows are padded and prefixed with `NN|`; a soft-wrapped JSON
    # line continues with the frame's left padding. Strip the row markers
    # first, then each row's padding, then join.
    rows = [re.sub(r"^\s*\d+\|", "", row) for row in blob.splitlines()]
    joined = "".join(row.strip() for row in rows)
    try:
        value = json.loads(joined)
    except ValueError as error:
        return {"mode_json": (False, f"unparseable: {error}: {joined[:200]!r}")}
    labels = value.get("labels") or []
    ok = "normal" in labels and "plan" in labels and isinstance(
        value.get("definitions"), list
    )
    return {"mode_json": (ok, f"mode={value.get('mode')!r} labels={labels}")}