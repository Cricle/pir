# -*- coding: utf-8 -*-
# A 15-option extension `ctx.ui.select` on a 40-row terminal keeps its frame
# inside the screen and windows itself around the cursor.
#
# The un-windowed dialog painted every option: on a short terminal the dock
# clamped the overrun from the top, so the title, the border and the key hint
# (the way OUT) were pushed off screen. The list now shows a cursor-following
# window with `… N more below` markers; Esc still closes it.
#
# The extension registers a `/bigsel` command; the mock model only supplies a
# turn so `session_start` has fired for the extension host.
import os

_HERE = os.path.dirname(os.path.abspath(__file__))
_EXT_DIR = os.path.join(_HERE, "..", "out")
os.makedirs(_EXT_DIR, exist_ok=True)
_EXT_PATH = os.path.join(_EXT_DIR, "big_select_ext.js")
with open(_EXT_PATH, "w", encoding="utf-8") as _f:
    _f.write(
        """
        export default function (pi) {
            pi.registerCommand("bigsel", {
                description: "open a 15-option select",
                handler: async (_args, ctx) => {
                    const options = [];
                    for (let i = 1; i <= 15; i++) {
                        options.push(`option-${String(i).padStart(2, "0")}`);
                    }
                    const choice = await ctx.ui.select("Big select", options);
                    ctx.ui.notify(
                        choice === undefined ? "bigsel cancelled" : `bigsel chose ${choice}`,
                        "info");
                },
            });
        }
        """
    )

NAME = "s70_big_select"
OFFLINE = False
TIMEOUT = 180
ARGS = ["-e", _EXT_PATH]
MOCK_SCRIPT = [
    {"text": "ok", "chunks": 3, "chunk_delay_ms": 60},
]
OPS = [
    ("wait_quiet", 4),
    ("log", "one turn so the extension host has started"),
    ("send", b"hi\r"),
    ("wait", 2.5),
    ("wait_quiet", 3),
    # The 15 options fit a 40-row terminal, so the windowing only shows on a
    # SHORT screen: shrink to 24 rows first, the height the old un-windowed
    # dialog used to overflow.
    ("log", "shrink the terminal to 24 rows"),
    ("resize", 120, 24),
    ("wait", 1.0),
    ("log", "open the 15-option select"),
    ("send", b"/bigsel\r"),
    ("wait", 1.5),
    ("snap", "s70_open"),
    ("log", "walk to the last option; the window must follow the cursor"),
    ("send", b"\x1b[B" * 14),
    ("wait", 1.0),
    ("snap", "s70_scrolled"),
    ("log", "Esc cancels; the extension reports the cancellation"),
    ("send", b"\x1b"),
    ("wait", 1.0),
    ("snap", "s70_cancelled"),
    # Restore the canonical geometry for the driver's teardown checks.
    ("resize", 120, 40),
    ("wait", 0.8),
]
CHECKS = [
    # The frame is on screen WITH its hint: the head shows the first options
    # and the below-marker says how many are off the window.
    ("screen_contains", "s70_open", "Big select"),
    ("screen_contains", "s70_open", "option-01"),
    ("screen_contains", "s70_open", "more below"),
    ("screen_contains", "s70_open", "esc cancel"),
    ("screen_not_contains", "s70_open", "option-15"),
    # After 14 Downs the window has followed: the last option is visible and
    # an above-marker names the hidden head.
    ("screen_contains", "s70_scrolled", "option-15"),
    ("screen_contains", "s70_scrolled", "more above"),
    ("screen_not_contains", "s70_scrolled", "option-01"),
    # Esc reports the cancel and returns to the editor.
    ("screen_contains", "s70_cancelled", "bigsel cancelled"),
    ("screen_not_contains", "s70_cancelled", "Big select"),
    ("editor_not_contains", "s70_cancelled", "bigsel"),
    ("restore_markers",),
]