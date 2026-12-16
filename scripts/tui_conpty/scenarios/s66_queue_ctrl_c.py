# -*- coding: utf-8 -*-
# Ctrl+C during a streaming run restores BOTH queued messages to the editor.
#
# The old Ctrl+C branch aborted the run and left the queue to die with it: the
# `Steering:`/`Follow-up:` rows vanished and the texts were unreachable. Esc
# and Ctrl+C now share `abort_restoring_queue` (dequeue BEFORE abort — a
# dequeue after the teardown races it), so one Ctrl+C returns both messages to
# the composer, above the draft, joined by blank lines.
NAME = "s66_queue_ctrl_c"
OFFLINE = False
TIMEOUT = 180
_DRIFT = "restored steering text"
_TAIL = "restored follow-up text"
MOCK_SCRIPT = [
    # One long first step: the run stays in flight long enough for two queue
    # submissions and the Ctrl+C.
    {"text": "first hold", "chunks": 2, "chunk_delay_ms": 100, "hold_ms": 9000},
    # The aborted run's follow-up work never arrives; a short settle text keeps
    # the loop observable if the abort order is wrong.
    {"text": "after abort", "chunks": 4, "chunk_delay_ms": 100},
]
OPS = [
    ("wait_quiet", 4),
    ("log", "start a run that holds for several seconds"),
    ("send", b"hold the floor\r"),
    ("wait", 1.5),
    ("log", "two more Enters while streaming = two queued steering messages"),
    ("send", (_DRIFT + "\r").encode()),
    ("wait", 0.8),
    ("send", (_TAIL + "\r").encode()),
    ("wait", 1.2),
    ("snap", "s66_queued"),
    ("log", "one Ctrl+C: the run aborts and both texts return to the editor"),
    ("send", b"\x03"),
    ("wait", 2.5),
    ("snap", "s66_restored"),
]
CHECKS = [
    # Both submissions are visible as queued rows before the abort.
    ("screen_contains", "s66_queued", "Steering: " + _DRIFT),
    ("screen_contains", "s66_queued", "Steering: " + _TAIL),
    ("screen_contains", "s66_queued", "to edit all queued messages"),
    # After Ctrl+C the queue display is gone and both texts sit in the
    # composer, one blank line apart.
    ("screen_not_contains", "s66_restored", "Steering: " + _DRIFT),
    ("screen_not_contains", "s66_restored", "Steering: " + _TAIL),
    ("editor_contains", "s66_restored", _DRIFT),
    ("editor_contains", "s66_restored", _TAIL),
    # The restore is announced with the count, not silently.
    ("screen_contains", "s66_restored", "Restored 2 queued messages to editor"),
    ("restore_markers",),
]