# -*- coding: utf-8 -*-
# The normal session panel (`ctrl+shift+m` with no mode active) is a DECISION
# surface, not a stub: it lists the live facts the band compresses and lets the
# user decide the pending approval in place (`a` approve, `d` deny,
# `r` request changes).
#
# A foreman session with `approvals=manual` blocks its first worker
# delegation. The panel opened by the chord must show the worker record with
# the `→` marker on it and the key hint; pressing `a` approves it through the
# same path `/approvals` uses, so the retried worker runs and the session
# reaches VERIFIED without ever typing a slash command.
NAME = "s64_session_panel"
OFFLINE = False
TIMEOUT = 240
MOCK_SCRIPT = [
    # 1. First worker delegation is blocked by the approval gate.
    {"tool_call": {"name": "subagent",
                   "arguments": {"agent": "worker",
                                 "task": "write the panel worker proof"}}},
    # 2. The foreman settles and waits for a decision.
    {"text": "waiting for the panel approval", "chunks": 8, "chunk_delay_ms": 100},
    # 3. After the panel's `a`, the retried worker is admitted.
    {"tool_call": {"name": "subagent",
                   "arguments": {"agent": "worker",
                                 "task": "write the panel worker proof"}}},
    # 4-5. Worker child (normal mode): write the proof, then finish.
    {"route": "worker",
     "tool_call": {"name": "bash",
                   "arguments": {"command": "printf PANEL_OK > panel.txt"}}},
    {"route": "worker", "text": "worker done", "chunks": 10, "chunk_delay_ms": 100},
    # 6. The foreman calls the real reviewer.
    {"tool_call": {"name": "subagent",
                   "arguments": {"agent": "reviewer",
                                 "task": "verify panel.txt contains PANEL_OK and reply PASS or FAIL"}}},
    # 7. Reviewer child.
    {"route": "reviewer",
     "text": "PASS\nEvidence: panel.txt contains PANEL_OK.", "chunks": 30,
     "chunk_delay_ms": 100},
    # 8. Foreman final answer.
    {"text": "review PASS: panel flow complete: PANEL_OK verified", "chunks": 10,
     "chunk_delay_ms": 100},
]
OPS = [
    ("wait_quiet", 4),
    ("log", "foreman with manual approvals -> the first worker is gated"),
    ("send", b"/mode foreman\r"),
    ("wait", 1.2),
    ("send", b"/foreman approvals manual\r"),
    ("wait", 1.2),
    ("send", b"do the panel task\r"),
    ("wait_quiet", 4),
    ("snap", "s64_pending"),
    ("log", "open the session panel with the chord, not a slash command"),
    ("send", b"\x1b[109;6u"),
    ("wait", 1.5),
    ("snap", "s64_panel"),
    ("log", "`a` approves the selected record in place"),
    ("send", b"a"),
    ("wait", 1.5),
    ("snap", "s64_decided"),
    ("log", "wait for the retried worker and reviewer PASS"),
    ("wait", 10.0),
    ("wait_quiet", 3),
    ("snap", "s64_verified"),
]
CHECKS = [
    ("screen_contains", "s64_pending", "FOREMAN APPROVAL"),
    # The notice points at the panel chord and keeps the typed fallback.
    ("screen_contains", "s64_pending", "Press ctrl+shift+m to decide (a/d/r), or"),
    ("screen_contains", "s64_pending", "run /approvals"),
    # The panel: the mode's own title, the live worker record under the
    # cursor, and the decision keys spelled out.
    ("screen_contains", "s64_panel", "Mode panel · Foreman · planning"),
    ("screen_contains", "s64_panel", "→ worker"),
    ("screen_contains", "s64_panel", "↑/↓ select · a approve · d deny"),
    # Approving through the panel is the same decision `/approvals` makes.
    ("screen_contains", "s64_decided", "APPROVAL APPROVED"),
    ("screen_contains", "s64_decided", "panel.txt"),
    ("screen_contains", "s64_verified", "PANEL_OK"),
    ("screen_contains", "s64_verified", "review PASS"),
    ("screen_contains", "s64_verified", "PHASE: VERIFIED"),
    # The queue is empty again: neither the pending banner nor the footer cell.
    ("screen_not_contains", "s64_verified", "FOREMAN APPROVAL"),
    ("screen_not_contains", "s64_verified", "APPROVALS: 1"),
    ("restore_markers",),
]