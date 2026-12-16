# -*- coding: utf-8 -*-
# The `alt+o` tool-output pager: a targeted read of ONE finished tool call,
# instead of expanding every block with ctrl+o.
#
# The mock model runs one real `bash` call that prints 300 numbered rows. The
# collapsed transcript block keeps only its last `BASH_PREVIEW_LINES` (=5)
# visual rows, so the head is invisible there. `alt+o` opens the pager over the
# newest finished block and starts at the TOP (the head is what "what did it
# print" asks for), with its own scroll/page keys and the call's exit status in
# the title. PgDn moves the window, and Esc closes back to the transcript.
NAME = "s63_tool_output"
OFFLINE = False
TIMEOUT = 180

_PYTHON = "C:/wp/empty/tools/python312/python.exe"
_CMD = ("%s -c 'for i in range(1, 301): print(\"s63 row %%03d: payload\" %% i)'"
        % _PYTHON)

MOCK_SCRIPT = [
    {"tool_call": {"name": "bash", "arguments": {"command": _CMD}}},
    {"text": "S63-DONE", "chunks": 6, "chunk_delay_ms": 80},
]

OPS = [
    ("wait_quiet", 4),
    ("log", "one bash call printing 300 numbered rows"),
    ("send", b"print the numbered payload\r"),
    ("wait", 8.0),
    ("wait_quiet", 3.0),
    ("snap", "s63_collapsed"),
    ("log", "alt+o opens the pager over the newest finished block"),
    ("send", b"\x1bo"),
    ("wait", 1.5),
    ("snap", "s63_pager"),
    ("log", "PgDn moves the body window"),
    ("send", b"\x1b[6~"),
    ("wait", 0.8),
    ("snap", "s63_paged"),
    ("log", "Esc closes back to the transcript"),
    ("send", b"\x1b"),
    ("wait", 0.8),
    ("snap", "s63_closed"),
]

CHECKS = [
    # Collapsed: only the tail is in the transcript, and the expand affordance
    # is the global ctrl+o one (unchanged).
    ("screen_contains", "s63_collapsed", "s63 row 300: payload"),
    ("screen_not_contains", "s63_collapsed", "s63 row 001: payload"),
    ("screen_contains", "s63_collapsed", "ctrl+o to expand"),
    # The pager titles itself with the call and its status. An agent-side bash
    # result carries no exit status (only a user `!` block records one, and a
    # truncated shell result puts one in `details`), so a FINISHED call reads
    # `done` — the old mapping called it `running`, which was a lie about the
    # block whose output this is.
    ("screen_contains", "s63_pager", "Tool output · bash · done"),
    # ...and starts at the head the collapsed block could not show.
    ("screen_contains", "s63_pager", "s63 row 001: payload"),
    ("screen_contains", "s63_pager", "Esc closes"),
    # PgDn: the head scrolls out, a later row enters (viewport-sized page).
    ("screen_not_contains", "s63_paged", "s63 row 001: payload"),
    ("screen_contains", "s63_paged", "s63 row 034: payload"),
    # Esc returns the transcript, with the collapsed block's tail visible again.
    ("screen_not_contains", "s63_closed", "Tool output · bash"),
    ("screen_contains", "s63_closed", "s63 row 300: payload"),
    ("restore_markers",),
]