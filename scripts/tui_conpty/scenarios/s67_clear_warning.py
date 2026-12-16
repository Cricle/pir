# -*- coding: utf-8 -*-
# `/clear` while a run streams: warn, then start the new session.
#
# `/clear` is `/new`'s alias (the autocomplete says so), and it silently threw
# away the streaming turn's partial output. It now prints the same Warning
# `/sessions new` prints before the reset notice, so the transcript change
# explains itself.
NAME = "s67_clear_warning"
OFFLINE = False
TIMEOUT = 180
MOCK_SCRIPT = [
    # A long first step keeps the run in flight across the `/clear`.
    {"text": "clear hold", "chunks": 2, "chunk_delay_ms": 100, "hold_ms": 8000},
    # The new session's own turn, so the loop stays observable after the swap.
    {"text": "fresh session answer", "chunks": 6, "chunk_delay_ms": 100},
]
OPS = [
    ("wait_quiet", 4),
    ("send", b"hold this run\r"),
    ("wait", 1.5),
    ("snap", "s67_running"),
    ("log", "clear while the run is still streaming"),
    ("send", b"/clear\r"),
    ("wait", 2.5),
    ("snap", "s67_cleared"),
]
CHECKS = [
    # The old transcript and its run were there before.
    ("screen_contains", "s67_running", "hold this run"),
    # The warning precedes the reset notice; both survive in the new
    # transcript (the reset clears the CHAT, and these two notices are pushed
    # after it).
    ("screen_contains", "s67_cleared", "Starting a new session aborts the current run"),
    ("screen_contains", "s67_cleared", "New session started"),
    # The outgoing run's user bubble is gone: this is a new session, not an
    # appended notice.
    ("screen_not_contains", "s67_cleared", "hold this run"),
    ("restore_markers",),
]