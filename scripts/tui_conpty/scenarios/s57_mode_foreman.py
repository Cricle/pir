# -*- coding: utf-8 -*-
# Real-TUI acceptance for the user-triggered foreman mode.
#
# The mock model tries a direct `bash` call after /mode foreman. The mode
# builtin must block it at the tool_call seam and show the delegation reason.
# The model then delegates to a real `subagent` worker (which writes a proof
# file in its normal-mode child session), tries to finish WITHOUT a reviewer,
# gets sent back by the agent_before_settle gate, calls a real `reviewer`
# subagent that replies PASS, and only then finishes. /mode normal must clear
# the footer badge; /mode plan must enable the read-only plan mode and clear
# again on /mode normal.
NAME = "s57_mode_foreman"
OFFLINE = False
TIMEOUT = 180
MOCK_SCRIPT = [
    # The foreman's own turns carry no `route`; a child's do. Without the split
    # the two conversations share one cursor, so the foreman's next turn can be
    # answered with a child's closing text (the parent then never emits the
    # reviewer call and the gate settles UNVERIFIED).
    #
    # `hold_ms` keeps a turn open long enough to snapshot the state it produced.
    # The mock otherwise answers in microseconds, so the whole run finishes
    # between two screens and a mid-run frame (the blocked tool result, the
    # settle gate's nudge) can never be observed. The hold belongs on the step
    # that comes AFTER the blocked call: the block message is on screen once
    # the bash result returns, and it stays there while this turn is held.
    #
    # 1. The foreman tries a direct bash call: it must be blocked.
    {"tool_call": {"name": "bash", "arguments": {"command": "printf blocked"}}},
    # 2. The foreman delegates to the real `subagent` tool. Held, so the blocked
    #    bash result from step 1 is still on screen when `s57_blocked` is taken.
    {"hold_ms": 2500,
     "tool_call": {"name": "subagent",
                   "arguments": {"agent": "worker",
                                 "task": "write the worker proof file"}}},
    # 3-4. The worker child runs in normal mode and writes the proof. The
    # paced text keeps the run observable long enough for the snapshots.
    {"route": "worker",
     "tool_call": {"name": "bash",
                   "arguments": {"command": "printf WORKER_OK > worker.txt"}}},
    {"route": "worker", "text": "worker done", "chunks": 20, "chunk_delay_ms": 100},
    # 5-6. The foreman greps the proof (read-only tools stay available; a
    # collapsed `read` hides its body, while grep renders the matching line).
    #
    # The hold is load-bearing here: `subagent` returns a placeholder
    # immediately (the TUI defaults it to the background form), so without it
    # the parent's grep races the child's `bash` write and reads a path that
    # does not exist yet — the screen then carries `Path not found`, and a
    # check for the bare string `WORKER_OK` would still pass on the call row
    # alone. The child finishes in ~1.3s, so a 2s hold lands the grep after
    # the write but before the `s57_gate` snapshot (a longer hold pushes the
    # whole result row past that snapshot and out of the transcript window).
    {"hold_ms": 2000,
     "tool_call": {"name": "grep",
                   "arguments": {"pattern": "WORKER_OK", "path": "worker.txt"}}},
    # 7. The foreman tries to finish without a reviewer: the settle gate must
    #    inject FOREMAN GATE and continue the run.
    {"text": "foreman turn complete", "chunks": 10, "chunk_delay_ms": 100},
    # 8. After the gate, the foreman calls the real reviewer subagent.
    {"tool_call": {"name": "subagent",
                   "arguments": {"agent": "reviewer",
                                 "task": "verify worker.txt contains WORKER_OK and reply PASS or FAIL with evidence"}}},
    # 9. The reviewer child replies PASS (paced so the gate footer stays
    #    observable before the verdict clears it).
    {"route": "reviewer",
     "text": "PASS\nEvidence: worker.txt contains WORKER_OK.", "chunks": 40,
     "chunk_delay_ms": 100},
    # 10. The foreman can now finish.
    {"text": "review PASS: WORKER_OK verified; foreman complete", "chunks": 10,
     "chunk_delay_ms": 100},
]
OPS = [
    ("wait_quiet", 4),
    ("log", "enter foreman mode"),
    ("send", b"/mode foreman\r"),
    ("wait", 1.2),
    ("snap", "s57_foreman_on"),
    ("log", "send a prompt; the mock model tries a direct bash call"),
    ("send", b"do the task\r"),
    ("wait", 1.8),
    ("snap", "s57_blocked"),
    ("log", "wait for the premature finish and the settle gate"),
    ("wait", 4.0),
    ("snap", "s57_gate"),
    ("log", "wait for the reviewer PASS and the final answer"),
    ("wait", 9.0),
    ("wait_quiet", 3),
    ("snap", "s57_reviewer"),
    ("log", "return to normal mode"),
    ("send", b"/mode normal\r"),
    ("wait", 1.2),
    ("snap", "s57_normal"),
    ("log", "plan mode is a read-only investigation mode"),
    ("send", b"/mode plan\r"),
    ("wait", 1.2),
    ("snap", "s57_plan"),
    ("log", "leave plan mode"),
    ("send", b"/mode normal\r"),
    ("wait", 1.2),
    ("snap", "s57_plan_normal"),
]
CHECKS = [
    ("screen_contains", "s57_foreman_on", "MODE: FOREMAN"),
    ("screen_contains", "s57_foreman_on", "Foreman mode enabled"),
    ("screen_contains", "s57_blocked", "Foreman mode: direct tool"),
    ("screen_contains", "s57_blocked", "Delegate this work"),
    # The grep RESULT shape, not the pattern: the call row itself renders
    # `grep /WORKER_OK/ in worker.txt`, so a bare "WORKER_OK" check passes
    # without the worker ever having written the file.
    ("screen_regex", "s57_gate", r"worker\.txt:\d+: WORKER_OK"),
    ("screen_contains", "s57_gate", "FOREMAN GATE"),
    ("screen_contains", "s57_reviewer", "review PASS"),
    ("screen_contains", "s57_reviewer", "PHASE: VERIFIED"),
    # The delivery report is posted as a presentation notice at the settle
    # boundary. A plan-only (builtin-only) extension handle still owns a UI
    # queue; the headless mirror must not swallow the notice before the TUI
    # can render it (this scenario caught exactly that regression).
    ("screen_contains", "s57_reviewer", "FOREMAN REPORT · VERIFIED"),
    ("screen_contains", "s57_reviewer", "Verification: reviewer PASS"),
    ("screen_contains", "s57_reviewer", "Next: review the diff"),
    ("screen_contains", "s57_normal", "Normal mode restored"),
    ("screen_not_contains", "s57_normal", "MODE: FOREMAN"),
    ("screen_not_contains", "s57_normal", "PHASE:"),
    ("screen_contains", "s57_plan", "MODE: PLAN"),
    ("screen_contains", "s57_plan", "Plan mode enabled"),
    ("screen_not_contains", "s57_plan", "MODE: FOREMAN"),
    ("screen_contains", "s57_plan_normal", "Normal mode restored"),
    ("screen_not_contains", "s57_plan_normal", "MODE: PLAN"),
    ("screen_not_contains", "s57_plan_normal", "PHASE:"),
    ("restore_markers",),
]

import os as _os


def _long(path):
    absolute = _os.path.abspath(path)
    if _os.name != "nt" or absolute.startswith("\\\\"):
        return path
    return "\\\\?\\" + absolute


def VERIFY(scen_dir):
    """Prove the worker's write happened, independently of the screen.

    The screen asserts the grep *result* row; this asserts the file the grep
    read. Both matter because the two failure modes are different: a missing
    result row can mean the worker never wrote (a delegation bug) or that the
    parent raced the child (a timing bug), and only the disk tells them apart.
    """
    proof = _os.path.join(scen_dir, "agent", "worker.txt")
    try:
        with open(_long(proof), "r", encoding="utf-8", errors="replace") as handle:
            content = handle.read()
    except OSError as exc:
        return {"worker_proof": (False, f"worker.txt unreadable: {exc}")}
    return {"worker_proof": ("WORKER_OK" in content, f"worker.txt={content!r}")}
