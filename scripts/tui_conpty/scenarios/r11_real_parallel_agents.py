# -*- coding: utf-8 -*-
# REAL-PROVIDER multi-agent OBSERVATION PROBE (non-gating, like r06/r07/r08).
#
# Purpose: ask the real model to delegate two worker subagents in parallel and
# then open the /subagents board. This is a PROBE, not a pass/fail gate, because
# instruction-following is the model's, not the product's: on 2026-12-11 the
# `subagent` tool was proven available in normal mode (s52's VERIFY records
# tool calls ['bash','edit','memory','read','subagent','todo'] on the same
# binary) and foreman delegation works (r04), yet deepseek-v4.1-flash did not
# reliably CHOOSE subagent for a free-form parallel task — it bypassed with bash
# once, and hallucinated "no subagent tool" and refused another time.
#
# So the gate is only the clean-quit/restore contract; the campaign summariser
# reports what actually happened per run: subagent tool calls, files written,
# turns/tokens. The scenario still exercises the /subagents overlay and the real
# subagent tool wiring (it just does not fail the suite when the model declines).
NAME = "r11_real_parallel_agents"
NEEDS_REAL_PROVIDER = True
OFFLINE = False
TIMEOUT = 480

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
    ("log", "ask the real model to delegate two worker subagents in parallel"),
    # Path-like tokens open the @file popup; split text/Esc/Enter.
    (
        "send",
        b"Use the subagent tool in parallel mode (a tasks array) to delegate TWO "
        b"worker tasks at once. Task one (agent worker): using bash, write "
        b"r11_a.txt containing exactly A_OK. Task two (agent worker): using bash, "
        b"write r11_b.txt containing exactly B_OK. After both subagents finish, "
        b"reply with ONLY the token R11_DONE.",
    ),
    ("wait", 0.6),
    ("send", b"\x1b"),
    ("wait", 0.3),
    ("send", b"\r"),
    ("wait", 90.0),
    ("snap", "r11_mid"),
    ("wait_quiet", 25),
    ("snap", "r11_done"),
    ("log", "open the subagents overlay to see the run board"),
    ("send", b"/subagents\r"),
    ("wait", 2.5),
    ("snap", "r11_overlay"),
    ("send", b"\x1b"),
    ("wait", 1.0),
    ("send", b"/quit\r"),
]

CHECKS = [
    ("restore_markers",),
]


def OBSERVE(scen_dir):
    """Record (never gate) what the model actually did — surfaced by the report.

    Kept separate from VERIFY so a declining model cannot turn a product probe
    into a red suite; the values still appear in the driver log / report.
    """
    agent = _os.path.join(scen_dir, "agent")
    facts = {}
    for name, want in (("r11_a.txt", "A_OK"), ("r11_b.txt", "B_OK")):
        try:
            text = open(_long(_os.path.join(agent, name)), encoding="utf-8").read().strip()
            facts[name] = text
        except OSError:
            facts[name] = None
    subagent_calls = 0
    for path in _glob.glob(_os.path.join(agent, "sessions", "*", "*.jsonl")):
        if path.endswith(".foreman.jsonl"):
            continue
        try:
            fh = open(_long(path), encoding="utf-8", errors="replace")
        except OSError:
            continue
        with fh:
            for line in fh:
                try:
                    e = _json.loads(line)
                except ValueError:
                    continue
                m = e.get("message") or {}
                content = m.get("content")
                if isinstance(content, list):
                    for block in content:
                        if isinstance(block, dict) and block.get("type") == "toolCall" \
                                and block.get("name") == "subagent":
                            subagent_calls += 1
    facts["subagent_calls"] = subagent_calls
    return facts

