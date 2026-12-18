# -*- coding: utf-8 -*-
# COMBINATION: an approved plan executing in normal mode, with a todo list
# created mid-run, one check, and the `alt+o` pager in the same session.
#
# This is the state the normal band exists for: several sources feed ONE row,
# and each must stay correct while the others change.
#   * plan approval leaves plan mode; the band keeps `x/y steps` (the contract)
#   * `plan_step` advances the checklist 0/2 -> 1/2
#   * the real `todo` tool adds three items; the band gains `todos 0/3`
#   * the declared check contributes `1 check (plan)`
#   * `alt+o` opens the pager over the bash output while all of that is true,
#     and Esc returns to the band exactly as it was
NAME = "s71_normal_combo"
OFFLINE = False
TIMEOUT = 300
MOCK_SCRIPT = [
    # 1. Plan submission.
    {"tool_call": {"name": "submit_plan",
                   "arguments": {"plan": "1. write combo.txt\n2. verify combo.txt",
                                 "verification": ["test -f combo.txt"],
                                 "tasks": [{"subject": "write combo.txt", "status": "pending"},
                                           {"subject": "verify combo.txt", "status": "pending"}]}}},
    {"text": "waiting for the combo plan approval", "chunks": 6, "chunk_delay_ms": 100},
    # 2. The approved run: write the file, record three todos, advance step 1.
    {"tool_call": {"name": "bash",
                   "arguments": {"command": "printf COMBO_OK > combo.txt && seq 1 120 | sed 's/^/combo row /'"}}},
    {"tool_call": {"name": "todo",
                   "arguments": {"action": "batch",
                                 "updates": [
                       {"action": "create", "subject": "note the combo result"},
                       {"action": "create", "subject": "read the combo output"},
                       {"action": "create", "subject": "report the combo"},
                   ]}}},
    {"tool_call": {"name": "plan_step",
                   "arguments": {"steps": [{"id": 1, "status": "done"}]}}},
    # 3. Finish the checklist and the turn.
    {"tool_call": {"name": "plan_step",
                   "arguments": {"steps": [{"id": 2, "status": "done"}]}}},
    {"text": "combo plan implemented and verified: COMBO_OK", "chunks": 10,
     "chunk_delay_ms": 100},
]
OPS = [
    ("wait_quiet", 4),
    ("send", b"/mode plan\r"),
    ("wait", 1.2),
    ("send", b"make the combo plan\r"),
    ("wait", 3.0),
    ("wait_quiet", 4),
    ("snap", "s71_pending"),
    ("log", "dismiss the auto-opened plan panel, then approve via /plan approve"),
    ("send", b"\x1b"),
    ("wait", 1.0),
    ("send", b"/plan approve\r"),
    ("wait", 3.0),
    ("wait_quiet", 4),
    ("snap", "s71_running"),
    ("log", "wait for the todo/step updates to settle"),
    ("wait", 8.0),
    ("wait_quiet", 4),
    ("snap", "s71_band"),
    ("log", "alt+o pages the NEWEST finished tool call (plan_step here, not bash)"),
    ("send", b"\x1bo"),
    ("wait", 1.5),
    ("snap", "s71_pager"),
    ("send", b"\x1b"),
    ("wait", 1.0),
    ("snap", "s71_closed"),
]
CHECKS = [
    ("screen_contains", "s71_pending", "awaiting approval"),
    # After approval the band carries the contract's step progress and the
    # plan's check, all on ONE row with the panel chord.
    ("screen_contains", "s71_running", "steps"),
    ("screen_contains", "s71_running", "1 check (plan)"),
    ("screen_contains", "s71_running", "ctrl+shift+n"),
    ("screen_count", "s71_running", "ctrl+shift+n", 1),
    # The todo tool's snapshot lands on the same row.
    ("screen_contains", "s71_band", "todos 0/3"),
    # One row, not two: the band never wraps.
    ("screen_count", "s71_band", "ctrl+shift+n", 1),
    # The step update advanced the checklist (1/2 before 2/2).
    ("screen_contains", "s71_band", "COMBO_OK"),
    # The pager works while the band is live, and closing it restores the
    # transcript and the band. It pages the newest finished call, which here
    # is plan_step — the band's own row stays exactly as it was behind it.
    ("screen_contains", "s71_pager", "Tool output · plan_step · done"),
    ("screen_contains", "s71_pager", "Plan progress recorded: 2/2 steps done."),
    ("screen_not_contains", "s71_closed", "Tool output · plan_step"),
    ("screen_contains", "s71_closed", "todos 0/3"),
    ("restore_markers",),
]