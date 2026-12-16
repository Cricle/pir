# -*- coding: utf-8 -*-
# COMBINATION: queue → Ctrl+C restore → type → `/clear` guard, in one session.
#
# Three input-area behaviours chained: two Enters queue steering messages, one
# Ctrl+C aborts AND restores both to the composer, clearing the composer leaves
# a real draft, and a `/clear` while the next run streams warns before it wipes
# the transcript. Each step's own scenario exists (s66/s67); this proves the
# state transitions hold together.
NAME = "s73_queue_combo"
OFFLINE = False
TIMEOUT = 240
_FIRST = "queued message one"
_SECOND = "queued message two"
_DRAFT = "a fresh draft after the restore"
MOCK_SCRIPT = [
    {"text": "first hold", "chunks": 2, "chunk_delay_ms": 100, "hold_ms": 9000},
    # The draft's run must STILL be streaming when `/clear` arrives, so the
    # short text is followed by a long hold.
    {"text": "draft hold", "chunks": 2, "chunk_delay_ms": 100, "hold_ms": 8000},
]
OPS = [
    ("wait_quiet", 4),
    ("send", b"hold for the queue combo\r"),
    ("wait", 1.5),
    ("log", "queue two steering messages"),
    ("send", (_FIRST + "\r").encode()),
    ("wait", 0.8),
    ("send", (_SECOND + "\r").encode()),
    ("wait", 1.0),
    ("snap", "s73_queued"),
    ("log", "Ctrl+C restores both to the composer"),
    ("send", b"\x03"),
    ("wait", 2.0),
    ("snap", "s73_restored"),
    ("log", "clear the restored text and write a real draft"),
    ("send", b"\x03"),
    ("wait", 0.8),
    ("send", _DRAFT.encode()),
    ("wait", 0.8),
    ("snap", "s73_draft"),
    ("log", "submit the draft; /clear while it streams"),
    ("send", b"\r"),
    ("wait", 1.5),
    ("send", b"/clear\r"),
    ("wait", 2.5),
    ("snap", "s73_cleared"),
]
CHECKS = [
    # Both queued rows, then both texts in the composer after the abort.
    ("screen_contains", "s73_queued", "Steering: " + _FIRST),
    ("screen_contains", "s73_queued", "Steering: " + _SECOND),
    ("screen_contains", "s73_restored", "Restored 2 queued messages to editor"),
    ("editor_contains", "s73_restored", _FIRST),
    ("editor_contains", "s73_restored", _SECOND),
    # The third Ctrl+C cleared the editor (idle clear, not another restore),
    # and the typed draft is alone there.
    ("editor_contains", "s73_draft", _DRAFT),
    ("editor_not_contains", "s73_draft", _FIRST),
    # The draft ran; `/clear` warned about the streaming run and reset.
    ("screen_contains", "s73_cleared", "Starting a new session aborts the current run"),
    ("screen_contains", "s73_cleared", "New session started"),
    ("screen_not_contains", "s73_cleared", _DRAFT),
    ("restore_markers",),
]