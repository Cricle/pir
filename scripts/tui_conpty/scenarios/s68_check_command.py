# -*- coding: utf-8 -*-
# `/check` is the exit the `--check` flag never had.
#
# A session started with `--check "test -f never.txt"` arms a declared
# verification floor forever: the sidecar `<session>.checks.json` persisted it
# and there was no way to drop it. `/check` shows it, `/check clear` retires
# the gate AND deletes the sidecar, and `/check set <cmd>` re-arms a different
# command from inside the session. The band mirrors every state.
NAME = "s68_check_command"
OFFLINE = False
TIMEOUT = 180
ARGS = ["--check", "test -f never.txt"]
_NEW_CHECK = "test -f gate.txt"
MOCK_SCRIPT = [
    {"text": "ok", "chunks": 4, "chunk_delay_ms": 60},
]
OPS = [
    ("wait_quiet", 4),
    ("log", "the flag-armed check is on the band before any run"),
    ("snap", "s68_flag_armed"),
    ("log", "one ordinary prompt so the gate has run once; then inspect"),
    ("send", b"say ok\r"),
    ("wait", 2.5),
    ("wait_quiet", 3),
    ("send", b"/check\r"),
    ("wait", 1.2),
    ("snap", "s68_show"),
    ("log", "clear it: gate retired, sidecar deleted, band segment gone"),
    ("send", b"/check clear\r"),
    ("wait", 1.2),
    ("snap", "s68_cleared"),
    ("log", "set a new command from inside the session"),
    ("send", b"/check set " + _NEW_CHECK.encode() + b"\r"),
    ("wait", 1.2),
    ("snap", "s68_set"),
]
CHECKS = [
    ("screen_regex", "s68_flag_armed", r"1 check \(flag\)"),
    ("screen_contains", "s68_show", "Declared check (flag)"),
    ("screen_contains", "s68_show", "test -f never.txt"),
    # The clear is announced, and the band loses the segment.
    ("screen_contains", "s68_cleared", "Declared check cleared"),
    ("screen_not_contains", "s68_cleared", "1 check (flag)"),
    # Setting a new one brings the segment back with the new command.
    ("screen_contains", "s68_set", "Declared check set to"),
    ("screen_contains", "s68_set", _NEW_CHECK),
    ("screen_regex", "s68_set", r"1 check \(flag\)"),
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
    """The sidecar must end up holding the NEW command, source `flag`.

    A clear that only changed memory would leave the old file behind, and the
    next launch would silently re-arm the check the user removed.
    """
    import glob
    import json
    import os
    import time

    def sidecars():
        return glob.glob(
            os.path.join(scen_dir, "agent", "sessions", "**", "*.checks.json"),
            recursive=True,
        )

# `write_atomic_json` swaps the sidecar with a temp-file rename, so for a
    # few microseconds the path is absent. Reads go through `_long`: past 259
    # characters a plain `open()` fails with FileNotFoundError on every
    # attempt, which is indistinguishable from that window.
    outcomes = {}
    deadline = time.time() + 15.0
    raced = False
    while time.time() < deadline:
        paths = sidecars()
        if paths:
            outcomes = {}
            retry = False
            for path in paths:
                try:
                    with open(_long(path), encoding="utf-8") as handle:
                        value = json.load(handle)
                except FileNotFoundError:
                    retry = True
                    raced = True
                    continue
                except (OSError, ValueError) as error:
                    outcomes[os.path.basename(path)] = (False, f"unreadable: {error}")
                    continue
                checks = value.get("checks") or []
                outcomes[os.path.basename(path)] = (
                    checks == [_NEW_CHECK],
                    f"checks={checks!r} source={value.get('source')!r}",
                )
            if not retry and outcomes:
                return outcomes
        time.sleep(0.25)
    if not outcomes:
        return {
            "checks_sidecar": (
                False,
                "no .checks.json found"
                + (" (the atomic rewrite kept the path absent for 15s)"
                   if raced else
                   " (the sidecar never appeared; a write failure, not a race)"),
            )
        }
    return outcomes