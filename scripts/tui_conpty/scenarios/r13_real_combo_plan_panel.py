# -*- coding: utf-8 -*-
# REAL-PROVIDER combo: plan mode -> submit_plan -> open the PLAN PANEL UI ->
# approve -> execute -> the verification contract must actually run.
#
# This is the flagship "combination" case. Besides the plan->approve->execute
# flow (which r05 exercises), it is the only scenario that screenshots the
# redesigned full-screen PLAN PANEL (`/plan panel`): "Plan · 1/1 steps · awaiting
# approval", the file row, the ○ step rows, and the acceptance commands. The
# pass gate is the on-disk file + a real verification pass in the journal, so a
# green screen alone cannot pass it.
NAME = "r13_real_combo_plan_panel"
NEEDS_REAL_PROVIDER = True
OFFLINE = False
TIMEOUT = 600

import glob as _glob
import json as _json
import os as _os


def _long(path):
    absolute = _os.path.abspath(path)
    if _os.name != "nt" or absolute.startswith("\\\\"):
        return path
    return "\\\\?\\" + absolute


OPS = [
    ("wait_quiet", 4),
    ("send", b"/mode plan\r"),
    ("wait", 1.5),
    ("snap", "r13_plan"),
    ("log", "ask the real model to submit a concrete plan with tasks+verification"),
    (
        "send",
        b"Use submit_plan to submit a plan. The plan field: create a file "
        b"r13_combo.txt in the current directory containing exactly COMBO_OK, "
        b"then confirm it exists. verification: the array [\"test -f "
        b"r13_combo.txt\"]. tasks: two steps, {\"subject\":\"create "
        b"r13_combo.txt\"} and {\"subject\":\"verify r13_combo.txt exists\"}. Do "
        b"not use any other tool.",
    ),
    ("wait", 0.6),
    ("send", b"\x1b"),
    ("wait", 0.3),
    ("send", b"\r"),
    ("wait", 60.0),
    ("wait_quiet", 12),
    ("snap", "r13_pending"),
    ("log", "open the redesigned plan panel UI"),
    ("send", b"/plan panel\r"),
    ("wait", 2.5),
    ("snap", "r13_panel"),
    ("send", b"\x1b"),
    ("wait", 1.0),
    ("log", "approve the plan via /approvals"),
    ("send", b"/approvals\r"),
    ("wait", 2.0),
    ("snap", "r13_dialog"),
    ("send", b"\r"),
    ("wait", 2.5),
    ("snap", "r13_approved"),
    ("log", "let the approved-plan follow-up implement and verify with real tools"),
    ("wait", 90.0),
    ("wait_quiet", 15),
    ("snap", "r13_executed"),
    ("send", b"/quit\r"),
]

CHECKS = [
    ("screen_contains", "r13_plan", "MODE: PLAN"),
    ("screen_contains", "r13_pending", "PLAN APPROVAL"),
    # Plan panel UI (the redesign): status line, acceptance section, the command.
    ("screen_contains", "r13_panel", "Plan ·"),
    ("screen_contains", "r13_panel", "awaiting approval"),
    ("screen_contains", "r13_panel", "Acceptance commands:"),
    ("screen_contains", "r13_panel", "test -f r13_combo.txt"),
    # Approval dialog + approved state.
    ("screen_contains", "r13_dialog", "Plan & approvals"),
    ("screen_contains", "r13_approved", "Approved plan"),
    ("screen_not_contains", "r13_approved", "MODE: PLAN"),
    # The approval follow-up text reached the model and execution happened.
    ("screen_contains", "r13_executed", "Implement this plan now"),
    ("restore_markers",),
]


def VERIFY(scen_dir):
    out = {}
    agent = _os.path.join(scen_dir, "agent")
    try:
        text = open(_long(_os.path.join(agent, "r13_combo.txt")), encoding="utf-8").read().strip()
        out["file_written"] = (text == "COMBO_OK", f"r13_combo.txt={text!r}")
    except OSError as exc:
        out["file_written"] = (False, f"missing: {exc}")

    passed_id = None
    phase = None
    for path in _glob.glob(_os.path.join(agent, "sessions", "*", "*.foreman.jsonl")):
        try:
            with open(_long(path), encoding="utf-8") as f:
                for line in f:
                    try:
                        event = _json.loads(line)
                    except ValueError:
                        continue
                    if event.get("t") == "snapshot":
                        passed_id = event.get("verification_passed_id")
                        phase = event.get("phase")
        except OSError:
            continue
    out["contract_verified"] = (
        bool(passed_id) or phase == "VERIFIED",
        f"verification_passed_id={passed_id!r} phase={phase!r}",
    )
    return out
