# -*- coding: utf-8 -*-
# Plan-mode acceptance: submit_plan -> approval -> automatic switch to normal
# -> the approved plan is executed with full tools.
#
# Entering /mode plan hides mutating tools and exposes `submit_plan`. The mock
# model submits a plan, the tool call is blocked at the gate with a pending
# approval, and /approvals opens the dialog. Approving sends a follow-up that
# runs in normal mode and writes THE_PLAN_OK via bash; MODE: PLAN must clear.
NAME = "s59_mode_plan"
OFFLINE = False
TIMEOUT = 240
MOCK_SCRIPT = [
    # 1. The planner submits a concrete plan for approval. `tasks` is required
    #    (the plan of record carries an ordered checklist), so a call without
    #    it is refused by the schema before the gate ever sees it.
    {"tool_call": {"name": "submit_plan",
                   "arguments": {"plan": "1. write the plan proof file\n2. verify it",
                                 "verification": ["test -f plan.txt"],
                                 "tasks": [{"subject": "write the plan proof file",
                                            "status": "pending"},
                                           {"subject": "verify it", "status": "pending"}]}}},
    # 2. The planner settles and waits for the decision.
    {"text": "waiting for plan approval", "chunks": 8, "chunk_delay_ms": 100},
    # 3. After approval, the follow-up runs in NORMAL mode and implements.
    {"tool_call": {"name": "bash",
                   "arguments": {"command": "printf THE_PLAN_OK > plan.txt"}}},
    # 4. Final answer after implementation.
    {"text": "plan implemented: THE_PLAN_OK verified", "chunks": 10,
     "chunk_delay_ms": 100},
]
OPS = [
    ("wait_quiet", 4),
    ("log", "enter plan mode; mutating tools are hidden"),
    ("send", b"/mode plan\r"),
    ("wait", 1.2),
    ("snap", "s59_plan_on"),
    ("log", "send a prompt that attempts a direct mutation (must be blocked)"),
    ("send", b"make a plan\r"),
    ("wait", 3.0),
    ("snap", "s59_blocked"),
    ("log", "wait for the plan submission to settle; the plan panel opens on its own"),
    ("wait_quiet", 3),
    # The panel open is spawned from the submit gate; give it a tick to paint
    # before the screenshot (it was a race against the quiet-settle snap).
    ("wait", 1.5),
    ("snap", "s59_pending"),
    # The submit_plan tool call is marked blocked and awaits a decision; it
    # must not look like a failed tool.
    ("log", "the auto-opened plan panel is awaiting approval"),
    ("log", "approve the submitted plan in the panel"),
    ("send", b"a"),
    ("wait", 1.5),
    ("snap", "s59_approved"),
    ("log", "read the plan back: the decision must read `approved`, not a bare id"),
    ("send", b"/plan status\r"),
    ("wait", 1.5),
    ("snap", "s59_status"),
    ("log", "wait for the approved plan to execute in normal mode"),
    ("wait", 10.0),
    ("wait_quiet", 3),
    ("snap", "s59_implemented"),
    ("send", b"/mode normal\r"),
    ("wait", 1.2),
    ("snap", "s59_normal"),
]
CHECKS = [
    ("screen_contains", "s59_plan_on", "MODE: PLAN"),
    ("screen_contains", "s59_plan_on", "Plan mode enabled"),
    # The band names the surface, the activity and the plan panel's own chord
    # — `ctrl+shift+n`, not the foreman panel's `ctrl+shift+m`.
    ("screen_contains", "s59_plan_on", "Plan · planning"),
    ("screen_contains", "s59_plan_on", "ctrl+shift+n"),
    # The submitted plan's progress rides the band, and its acceptance
    # commands are the checks segment (`(plan)`), not a second count.
    ("screen_contains", "s59_pending", "2 steps"),
    ("screen_contains", "s59_pending", "1 check (plan)"),
    ("screen_contains", "s59_pending", "a approve · d deny · r request changes"),
    ("screen_contains", "s59_pending", "submit_plan"),
    ("screen_contains", "s59_pending", "blocked"),
    ("screen_contains", "s59_approved", "Implement this plan now."),
    ("screen_not_contains", "s59_approved", "MODE: PLAN"),
    # The approved contract is LIVE in normal mode: the band carries the plan's
    # step progress, its single `(plan)` check segment and the plan panel's
    # chord (checked on the settled snapshot so a repaint race cannot hide the
    # band row).
    ("screen_contains", "s59_status", "0/2 steps"),
    ("screen_contains", "s59_status", "1 check (plan)"),
    ("screen_contains", "s59_status", "ctrl+shift+n"),
    # The sidecar keeps the submission-time id, so `/plan status` has to say
    # how the journal decided. A bare `approval <id>` was indistinguishable from
    # a denial (a deny only clears the in-memory submission).
    # `approved <id>`: the id is random per submission, so the check must
    # not hardcode its leading characters (the old "approved pa" literal
    # only matched when the id happened to begin with "pa").
    ("screen_regex", "s59_status", r"Steps: 0/2 done · approved p[0-9a-f]+"),
    ("screen_not_contains", "s59_status", "· approval "),
    ("screen_contains", "s59_implemented", "THE_PLAN_OK"),
    ("screen_not_contains", "s59_implemented", "MODE: PLAN"),
    ("screen_contains", "s59_normal", "Already in normal mode."),
    ("screen_not_contains", "s59_normal", "MODE: PLAN"),
    ("restore_markers",),
]
