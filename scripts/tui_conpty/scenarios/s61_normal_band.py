# -*- coding: utf-8 -*-
# The normal session band: a baseline (Normal) session keeps a lightweight row
# under the editor that names what is actually armed.
#
# The `--check` flag arms a declared verification floor before the first prompt,
# and the mock model creates two todos through the real `todo` tool. The band
# must then read `1 check (flag)` and `todos 0/2`, with the session panel's
# chord on the same row. A session with nothing to say must grow no row at all,
# so the startup snapshot has no band.
NAME = "s61_normal_band"
OFFLINE = False
TIMEOUT = 180
ARGS = ["--check", "test -f never.txt"]
MOCK_SCRIPT = [
    # 1. The model records two todos through the real todo builtin. The tool
    #    commit publishes `todos_progress`, which the mode host turns into the
    #    band's `todos x/y` segment.
    {"tool_call": {"name": "todo",
                   "arguments": {"action": "batch",
                                 "updates": [
                       {"action": "create", "subject": "write the proof file"},
                       {"action": "create", "subject": "verify the proof file"},
                   ]}}},
    # 2. A held final text keeps the post-todo state on screen for the snapshots.
    {"text": "todos recorded: write the proof file, verify the proof file",
     "chunks": 10, "chunk_delay_ms": 100},
]
OPS = [
    ("wait_quiet", 4),
    ("log", "a fresh normal session with a check but no run yet"),
    ("snap", "s61_start"),
    ("log", "send a prompt; the mock records two todos"),
    ("send", b"track the remaining work\r"),
    ("wait", 3.0),
    ("wait_quiet", 3),
    ("snap", "s61_after_todos"),
    ("log", "open the session panel: it reports the same facts as text"),
    ("send", b"/check\r"),
    ("wait", 1.0),
    ("snap", "s61_check"),
]
CHECKS = [
    # Before the first run there is no todo/running-tool segment; only the
    # declared check has anything to say, so the band appears with it alone.
    ("screen_regex", "s61_start", r"1 check \(flag\) · ctrl\+shift\+m"),
    # After the todo commit the band carries both segments on ONE row.
    ("screen_regex", "s61_after_todos", r"1 check \(flag\) · todos 0/2 · ctrl\+shift\+m"),
    # The band is one row: the chord appears exactly once and does not wrap.
    ("screen_count", "s61_after_todos", "ctrl+shift+m", 1),
    ("screen_contains", "s61_check", "Declared check (flag)"),
    ("screen_contains", "s61_check", "test -f never.txt"),
    ("restore_markers",),
]