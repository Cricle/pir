# -*- coding: utf-8 -*-
# `/approvals` asks for a reason when a PLAN is denied with feedback.
#
# The picker's order is Cancel → Approve → Deny with feedback… → Deny →
# Review. The feedback entry opens an editor first; the typed text rides the
# denial follow-up (`User feedback:\n<text>`) so the planner has something to
# revise against, and the session STAYS in plan mode (a denied plan is not an
# execution contract). A cancelled editor keeps the request queued — covered
# by the unit suite; this scenario proves the normal path end to end.
NAME = "s65_approval_feedback"
OFFLINE = False
TIMEOUT = 240
_FEEDBACK = "make step 2 smaller"
MOCK_SCRIPT = [
    # 1. The planner submits a plan for approval.
    {"tool_call": {"name": "submit_plan",
                   "arguments": {"plan": "1. write the feedback proof\n2. also write a huge changelog",
                                 "verification": ["test -f feedback.txt"],
                                 "tasks": [{"subject": "write the feedback proof",
                                            "status": "pending"},
                                           {"subject": "also write a huge changelog",
                                            "status": "pending"}]}}},
    # 2. The planner settles and waits for the decision.
    {"text": "waiting for the plan decision", "chunks": 8, "chunk_delay_ms": 100},
    # 3. The revised plan arrives after the denial-with-feedback follow-up.
    {"tool_call": {"name": "submit_plan",
                   "arguments": {"plan": "1. write the feedback proof",
                                 "verification": ["test -f feedback.txt"],
                                 "tasks": [{"subject": "write the feedback proof",
                                            "status": "pending"}]}}},
    # 4. Final settle after the second submission.
    {"text": "revised plan submitted", "chunks": 8, "chunk_delay_ms": 100},
]
OPS = [
    ("wait_quiet", 4),
    ("send", b"/mode plan\r"),
    ("wait", 1.2),
    ("send", b"make a plan\r"),
    ("wait", 3.0),
    ("wait_quiet", 4),
    ("snap", "s65_pending"),
    ("log", "open the picker: Cancel leads, Approve second, Deny with feedback third"),
    ("send", b"/approvals\r"),
    ("wait", 1.5),
    ("snap", "s65_picker"),
    # Down twice: Cancel -> Approve -> Deny with feedback…
    ("send", b"\x1b[B"),
    ("wait", 0.3),
    ("send", b"\x1b[B"),
    ("wait", 0.3),
    ("send", b"\r"),
    ("wait", 1.2),
    ("snap", "s65_editor"),
    ("log", "type the reason and submit it"),
    ("send", _FEEDBACK.encode()),
    ("wait", 0.5),
    ("send", b"\r"),
    ("wait", 2.0),
    ("wait_quiet", 4),
    ("snap", "s65_denied"),
]
CHECKS = [
    ("screen_contains", "s65_pending", "PLAN APPROVAL"),
    # The picker lists the feedback entry next to the plain denials.
    ("screen_contains", "s65_picker", "Deny plan #"),
    ("screen_contains", "s65_picker", "with feedback"),
    # The editor asks for the reason, titled with the plan id.
    ("screen_contains", "s65_editor", "Deny plan"),
    ("screen_contains", "s65_editor", "with feedback"),
    # The decision lands as a denial, and the feedback text reaches the
    # transcript (the follow-up message is rendered there).
    ("screen_contains", "s65_denied", "Denied plan"),
    ("screen_contains", "s65_denied", _FEEDBACK),
    # A denied plan is not approved: the session stays in plan mode.
    ("screen_contains", "s65_denied", "MODE: PLAN"),
    ("screen_not_contains", "s65_denied", "Approved plan"),
    ("restore_markers",),
]