# -*- coding: utf-8 -*-
# The editor's visible height scales with the terminal: 40 rows -> 6 content
# rows (`editor_rows_for` = 15% clamped to 3..=8). A ten-line paste must show
# more than the old fixed three rows while still scrolling the overflow with a
# `↑ N more` marker on the top border.
NAME = "s62_editor_height"
OFFLINE = True
TIMEOUT = 120
MOCK_SCRIPT = [
    {"text": "ok", "chunks": 4, "chunk_delay_ms": 50},
]
_TEN_LINES = "\r".join("line-%02d" % i for i in range(1, 11))
OPS = [
    ("wait_quiet", 4),
    ("log", "paste ten lines into the 40-row editor"),
    ("send", _TEN_LINES.encode()),
    ("wait", 1.2),
    ("snap", "s62_pasted"),
    ("log", "submit so the pasted text is consumed and the editor returns to the draft state"),
    ("send", b"\r"),
    ("wait", 2.5),
    ("snap", "s62_submitted"),
]
CHECKS = [
    # A 40-row terminal gives 6 content rows: the tail of the paste is visible.
    ("editor_contains", "s62_pasted", "line-10"),
    # ...and the head has scrolled out. The old 3-row editor could not show
    # more than three of these lines at once.
    ("editor_not_contains", "s62_pasted", "line-01"),
    # The overflow is announced on the top border, not silently clipped.
    ("screen_regex", "s62_pasted", r"↑ ?\d+ more|more"),
    ("restore_markers",),
]