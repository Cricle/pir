# -*- coding: utf-8 -*-
# REAL-PROVIDER main-path task: read -> edit -> bash(test) on a real file, then
# prove the single-session token / cost surface by renaming the session and
# printing /session.
#
# The task is deterministic on disk (a buggy calc.py whose unittest fails); the
# VERIFY re-runs the suite with the harness interpreter, so a green screen that
# lies still fails. Screen checks are the UI evidence (tool cards, test output,
# the /session Name line).
NAME = "r10_real_main_tools"
NEEDS_REAL_PROVIDER = True
OFFLINE = False
TIMEOUT = 300

import os as _os
import subprocess as _sys_subprocess
import sys as _sys

# Absolute interpreter so the task's `python` does not depend on whatever is on
# the TUI child's PATH (the repo pins this one, as s52 does).
_PY = "C:/wp/empty/tools/python312/python.exe"
if not _os.path.isfile(_PY):
    _PY = _sys.executable

_CALC_BUGGY = """def add(a, b):
    # BUG: subtraction instead of addition
    return a - b
"""

_TEST_CALC = """import unittest

from calc import add


class TestAdd(unittest.TestCase):
    def test_add_positive(self):
        self.assertEqual(add(2, 3), 5)

    def test_add_zero(self):
        self.assertEqual(add(0, 0), 0)


if __name__ == "__main__":
    unittest.main()
"""


def _write(path, text):
    _os.makedirs(_os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write(text)


def _long(path):
    absolute = _os.path.abspath(path)
    if _os.name != "nt" or absolute.startswith("\\\\"):
        return path
    return "\\\\?\\" + absolute


def SETUP(agent_dir):
    _write(_os.path.join(agent_dir, "calc.py"), _CALC_BUGGY)
    _write(_os.path.join(agent_dir, "test_calc.py"), _TEST_CALC)


OPS = [
    ("wait_quiet", 4),
    ("log", "real main-path task: read the bug, edit the fix, run the tests"),
    # The prompt names calc.py / test_calc.py, which opens the @file popup that
    # would eat the first Enter (s52's split-send quirk): text, Esc, Enter.
    (
        "send",
        b"calc.py has a bug: add(a, b) subtracts instead of adding, so the unit "
        b"test fails. Using the relative path calc.py, read it, edit it so add "
        b"returns a + b, then run the tests with `" + _PY.encode() +
        b" -m unittest -v` and report the result. Do not change test_calc.py.",
    ),
    ("wait", 0.6),
    ("send", b"\x1b"),
    ("wait", 0.3),
    ("send", b"\r"),
    ("wait", 120.0),
    ("wait_quiet", 15),
    ("snap", "r10_fix"),
    ("log", "rename the session and print /session for the token surface"),
    ("send", b"/name demo\r"),
    ("wait", 3.0),
    ("snap", "r10_rename"),
    ("send", b"/session\r"),
    ("wait", 4.0),
    ("snap", "r10_session"),
    ("send", b"/quit\r"),
]

CHECKS = [
    # UI: the edit tool card named the file, and the bash run printed a passing suite.
    ("screen_contains", "r10_fix", "calc.py"),
    ("screen_contains", "r10_fix", "Ran 2 tests"),
    ("screen_contains", "r10_fix", "OK"),
    # /session surfaces the renamed session and its Tokens block.
    ("screen_contains", "r10_session", "Name: demo"),
    ("screen_contains", "r10_session", "Tokens"),
    ("restore_markers",),
]


def VERIFY(scen_dir):
    out = {}
    agent = _os.path.join(scen_dir, "agent")
    try:
        calc = open(_long(_os.path.join(agent, "calc.py")), encoding="utf-8").read()
        out["calc_fixed"] = (
            "a + b" in calc and "a - b" not in calc,
            f"calc.py has a + b, no a - b",
        )
    except OSError as exc:
        out["calc_fixed"] = (False, f"cannot read calc.py: {exc}")
    try:
        res = _sys_subprocess.run(
            [_PY, "-m", "unittest", "-v"],
            cwd=agent,
            capture_output=True,
            text=True,
            timeout=120,
        )
        tail = (res.stdout + res.stderr).strip().splitlines()[-2:]
        out["unittest_green"] = (res.returncode == 0, f"exit={res.returncode} tail={tail}")
    except Exception as exc:  # noqa: BLE001
        out["unittest_green"] = (False, f"run failed: {type(exc).__name__}: {exc}")
    return out
