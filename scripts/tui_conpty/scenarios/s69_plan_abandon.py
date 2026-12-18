# -*- coding: utf-8 -*-
# `/plan clear --force` abandons an approved, executing contract.
#
# An approved plan runs in normal mode under a verification contract; the
# plain `/plan clear` refuses then because the sidecar is the live checklist.
# `--force` cancels the contract through the mode host (journalling a
# contract_cancelled line) and KEEPS the sidecar as the audit record. After
# the cancellation the band's plan segments must be gone and an ordinary
# prompt must complete without the gate demanding the plan's verification.
NAME = "s69_plan_abandon"
OFFLINE = False
TIMEOUT = 240
MOCK_SCRIPT = [
    # 1. Submit a plan whose verification can never pass.
    {"tool_call": {"name": "submit_plan",
                   "arguments": {"plan": "1. start a long step\n2. abort it",
                                 "verification": ["test -f never-plan.txt"],
                                 "tasks": [{"subject": "start a long step",
                                            "status": "pending"},
                                           {"subject": "abort it", "status": "pending"}]}}},
    {"text": "waiting for the plan approval", "chunks": 6, "chunk_delay_ms": 100},
    # 2. After approval, the implementing run holds for a while (the contract
    #    is executing while the user forces it away).
    {"text": "implementing the plan", "chunks": 4, "chunk_delay_ms": 100,
     "hold_ms": 6000},
    # 3. An ordinary prompt after the cancellation: no plan gate may fire.
    {"text": "plain answer after the abort", "chunks": 8, "chunk_delay_ms": 100},
]
OPS = [
    ("wait_quiet", 4),
    ("send", b"/mode plan\r"),
    ("wait", 1.2),
    ("send", b"make the plan\r"),
    ("wait", 3.0),
    ("wait_quiet", 4),
    ("snap", "s69_pending"),
    ("log", "the auto-opened plan panel: a approves so the contract starts executing"),
    ("send", b"a"),
    ("wait", 2.0),
    ("snap", "s69_approved"),
    ("log", "plain clear refuses while the contract executes"),
    ("send", b"/plan clear\r"),
    ("wait", 1.2),
    ("snap", "s69_refused"),
    ("log", "force-cancel the contract; the sidecar is kept for audit"),
    ("send", b"/plan clear --force\r"),
    ("wait", 1.5),
    ("snap", "s69_forced"),
    ("log", "an ordinary prompt must now run without the plan gate"),
    ("send", b"just answer\r"),
    ("wait", 4.0),
    ("wait_quiet", 3),
    ("snap", "s69_after"),
]
CHECKS = [
    ("screen_contains", "s69_pending", "Plan ·"),
    ("screen_contains", "s69_pending", "awaiting approval"),
    ("screen_contains", "s69_approved", "PLAN APPROVED"),
    ("screen_contains", "s69_approved", "Implement this plan now."),
    # The refusal names the exit it has.
    ("screen_contains", "s69_refused", "was approved and is executing"),
    ("screen_contains", "s69_refused", "/plan clear --force"),
    # The forced path reports the cancellation and the kept file.
    ("screen_contains", "s69_forced", "cancelled"),
    ("screen_contains", "s69_forced", "kept for audit"),
    # The plan band is gone and the session is plainly normal.
    ("screen_not_contains", "s69_after", "MODE: PLAN"),
    ("screen_not_contains", "s69_after", "steps"),
    ("screen_contains", "s69_after", "plain answer after the abort"),
    ("restore_markers",),
]


def _long(path):
    """Verbatim Win32 path for >MAX_PATH reads (this host has
    LongPathsEnabled=0): `glob` succeeds past 259 chars but a plain `open()`
    does not, and the resulting FileNotFoundError reads exactly like the
    atomic-rename window — the mistake that made an earlier run report a
    deterministic path-length failure as a race."""
    import os as _os

    absolute = _os.path.abspath(path)
    if _os.name != "nt" or absolute.startswith("\\\\"):
        return path
    return "\\\\?\\" + absolute


def VERIFY(scen_dir):
    """The sidecar survives, and the journal's final state has no contract.

    The journal is compacted into a snapshot on settle (`write_snapshot`
    rewrites the whole file), so the transient `contract_cancelled` event line
    is not guaranteed to survive — the FINAL state is the assertion: the
    approved plan's file is still there (kept for audit) while the journal
    carries no armed contract and the session is back to normal/idle. Without
    `--force` that state is unreachable while the plan executes.
    """
    import glob
    import json
    import os
    import time

    outcomes = {}
    plans = glob.glob(os.path.join(scen_dir, "agent", "sessions", "**", "*.plan.json"),
                      recursive=True)
    outcomes["plan_sidecar_kept"] = (
        bool(plans),
        f"{len(plans)} sidecar(s): {[os.path.basename(p) for p in plans]}",
    )
    journals = glob.glob(os.path.join(scen_dir, "agent", "sessions", "**", "*.foreman.jsonl"),
                         recursive=True)
    if not journals:
        outcomes["journal_contract_released"] = (False, "no foreman journal")
        return outcomes

    def read_records(path):
        records = []
        with open(_long(path), encoding="utf-8") as handle:
            for line in handle:
                line = line.strip()
                if not line:
                    continue
                try:
                    records.append(json.loads(line))
                except ValueError:
                    continue
        return records

    for path in journals:
        # `write_snapshot` swaps the journal with a temp-file rename, so for a
        # few microseconds the path is absent. Reads go through `_long`: past
        # 259 characters a plain `open()` fails on EVERY attempt, which is
        # indistinguishable from that window.
        records = None
        deadline = time.time() + 15.0
        raced = False
        while time.time() < deadline:
            try:
                records = read_records(path)
                break
            except FileNotFoundError:
                raced = True
                time.sleep(0.25)
            except OSError as error:
                outcomes[os.path.basename(path)] = (False, f"unreadable: {error}")
                records = None
                break
        if records is None:
            outcomes[os.path.basename(path)] = (
                False,
                "unreadable: the atomic rewrite kept the path absent for 15s"
                if raced
                else "unreadable: the open failed for a non-race reason",
            )
            continue
        # Replay the stream the way the journal does: the last written state
        # is the last snapshot, or the running state after the last event.
        final = None
        for record in records:
            if record.get("t") == "snapshot":
                final = record
        if final is None:
            outcomes[os.path.basename(path)] = (False, "no snapshot written")
            continue
        contract = final.get("active_contract")
        ok = contract in (None, {}) and final.get("mode") == "normal"
        outcomes["journal_contract_released"] = (
            ok,
            f"mode={final.get('mode')!r} phase={final.get('phase')!r} "
            f"active_contract={contract!r} records={len(records)}",
        )
    return outcomes