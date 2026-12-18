# -*- coding: utf-8 -*-
# COMBINATION: foreman (manual approvals) + a real todo list + the session
# panel's `d` (deny) in one session.
#
# The mode band must carry the mode, its activity, the panel chord, the
# non-default approval setting AND the todo counts on one row. Opening the
# panel with the chord and pressing `d` denies the worker; the transcript
# prints the denial follow-up, the band's approval segment disappears, and
# `/mode normal` returns to a normal row that still carries the todos.
NAME = "s72_foreman_combo"
OFFLINE = False
TIMEOUT = 240
MOCK_SCRIPT = [
    # 1. The foreman records a todo list first, so the band has both sources.
    {"tool_call": {"name": "todo",
                   "arguments": {"action": "batch",
                                 "updates": [
                       {"action": "create", "subject": "inspect the combo tree"},
                       {"action": "create", "subject": "delegate the combo worker"},
                   ]}}},
    # 2. Then it delegates; manual approvals block the worker.
    {"tool_call": {"name": "subagent",
                   "arguments": {"agent": "worker",
                                 "task": "write the denied worker proof"}}},
    # 3. The foreman settles waiting for the decision.
    {"text": "waiting for the user decision", "chunks": 6, "chunk_delay_ms": 100},
    # 4. After the denial the foreman reports the blocker instead of retrying.
    {"text": "worker denied; reporting the blocker", "chunks": 8,
     "chunk_delay_ms": 100},
]
OPS = [
    ("wait_quiet", 4),
    ("send", b"/mode foreman\r"),
    ("wait", 1.2),
    ("send", b"/foreman approvals manual\r"),
    ("wait", 1.2),
    ("send", b"do the combo task\r"),
    ("wait_quiet", 4),
    ("snap", "s72_pending"),
    ("log", "the chord opens the panel; d denies the selected worker"),
    ("send", b"\x1b[109;6u"),
    ("wait", 1.5),
    ("snap", "s72_panel"),
    ("send", b"d"),
    ("wait", 1.5),
    ("snap", "s72_denied"),
    ("log", "back to normal: the mode band is replaced by the session band"),
    ("wait", 4.0),
    ("wait_quiet", 3),
    ("send", b"/mode normal\r"),
    ("wait", 1.5),
    ("snap", "s72_normal"),
]
CHECKS = [
    # The foreman band carries all four facts on one row.
    ("screen_contains", "s72_pending", "Foreman · "),
    ("screen_contains", "s72_pending", "approvals=manual"),
    ("screen_contains", "s72_pending", "todos 0/2"),
    # The band row itself names the chord exactly once; the mode-switch notice
    # and the approval notice also point at it, so a whole-screen count would
    # measure the copy, not the dock.
    ("screen_regex", "s72_pending", "Foreman · [^\n]*ctrl\\+shift\\+m"),
    ("screen_not_regex", "s72_pending", "Foreman · [^\n]*ctrl\\+shift\\+m[^\n]*ctrl\\+shift\\+m"),
    # The panel lists the worker under the cursor.
    ("screen_contains", "s72_panel", "Mode panel · Foreman"),
    ("screen_contains", "s72_panel", "→ worker"),
    # Denying through the panel prints the denial and drops the approval
    # segment from the band.
    ("screen_contains", "s72_denied", "APPROVAL DENIED"),
    ("screen_not_contains", "s72_denied", "1 approval"),
    # Back in normal: the session band replaces the mode band and keeps the
    # todo counts, but the mode's activity and settings are gone.
    ("screen_contains", "s72_normal", "Normal mode restored"),
    ("screen_contains", "s72_normal", "todos 0/2"),
    ("screen_not_contains", "s72_normal", "approvals=manual"),
    ("screen_not_contains", "s72_normal", "MODE: FOREMAN"),
    ("restore_markers",),
]