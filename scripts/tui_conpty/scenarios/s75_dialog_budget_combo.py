# -*- coding: utf-8 -*-
# A windowed select must fit the rows the dock ACTUALLY has left, with the
# session band and a queued message on screen too.
#
# The dialog's budget used to subtract only the editor and the footer, so every
# other dock row (the normal mode's status band, the `Steering:` rows of a
# queue, below-editor widgets, the autocomplete popup) was unaccounted for. The
# dialog then grew to fill the screen: on a 24-row terminal it painted five
# options, the dock exactly covered every row, and the transcript was pushed
# off the top entirely — the reply the user just triggered became unreadable
# while the dialog was open. With a taller dock the overrun goes further and
# the frame's top clamp starts eating the dialog's own border and title.
#
# s70 passes because its screen is otherwise empty, so this scenario is the
# combination that exposed the defect: `--check` gives the band a segment from
# the first frame, and a queued message rides below the editor.
#
# The band's `1 check (flag)` is the same segment s68 covers alone; here it is
# the budget's extra row, which is the point.
import os

_HERE = os.path.dirname(os.path.abspath(__file__))
_EXT_DIR = os.path.join(_HERE, "..", "out")
os.makedirs(_EXT_DIR, exist_ok=True)
_EXT_PATH = os.path.join(_EXT_DIR, "budget_combo_ext.js")
with open(_EXT_PATH, "w", encoding="utf-8") as _f:
    _f.write(
        """
        export default function (pi) {
            pi.registerCommand("budgetsel", {
                description: "open a 15-option select",
                handler: async (_args, ctx) => {
                    const options = [];
                    for (let i = 1; i <= 15; i++) {
                        options.push(`budget-${String(i).padStart(2, "0")}`);
                    }
                    const choice = await ctx.ui.select("Budget select", options);
                    ctx.ui.notify(
                        choice === undefined ? "budgetsel cancelled" : `budgetsel chose ${choice}`,
                        "info");
                },
            });
        }
        """
    )

NAME = "s75_dialog_budget_combo"
OFFLINE = False
TIMEOUT = 240
ARGS = ["-e", _EXT_PATH, "--check", "test -f gate.txt"]
_QUEUED = "keep this queued message"
MOCK_SCRIPT = [
    # A hold long enough to queue a second prompt while the first runs.
    {"text": "holding for the queue", "chunks": 3, "chunk_delay_ms": 100, "hold_ms": 9000},
    {"text": "after the hold", "chunks": 4, "chunk_delay_ms": 100},
]
OPS = [
    ("wait_quiet", 4),
    # The flag-armed check gives the band a segment BEFORE any turn: this is
    # the extra dock row the old budget did not subtract.
    ("log", "the --check floor is on the band from the first frame"),
    ("snap", "s75_band"),
    ("log", "start a run that holds, then queue a second prompt while it runs"),
    ("send", b"hold the floor\r"),
    ("wait", 1.5),
    ("send", (_QUEUED + "\r").encode()),
    ("wait", 1.2),
    ("snap", "s75_queued"),
    ("log", "shrink to 24 rows: the tightest budget the dialog must fit"),
    ("resize", 120, 24),
    ("wait", 1.0),
    ("log", "open the 15-option select with the band and the queue on screen"),
    ("send", b"/budgetsel\r"),
    ("wait", 1.5),
    ("snap", "s75_open"),
    ("log", "one Down: the window follows without losing its frame"),
    ("send", b"\x1b[B"),
    ("wait", 0.6),
    ("snap", "s75_moved"),
    ("log", "Esc cancels the dialog and returns to the editor"),
    ("send", b"\x1b"),
    ("wait", 1.0),
    ("snap", "s75_cancelled"),
    ("resize", 120, 40),
    ("wait", 0.8),
]
CHECKS = [
    # The band carries the flag-armed check (the row the budget must reserve).
    ("screen_regex", "s75_band", r"1 check \(flag\)"),
    # The queue is visible under the dock before the dialog opens.
    ("screen_contains", "s75_queued", "Steering: " + _QUEUED),
    # The dialog is open with its frame intact: title, head option, the
    # below-marker and the hint that names the way out.
    ("screen_contains", "s75_open", "Budget select"),
    ("screen_contains", "s75_open", "budget-01"),
    ("screen_contains", "s75_open", "more below"),
    ("screen_contains", "s75_open", "esc cancel"),
    ("screen_not_contains", "s75_open", "budget-15"),
    # THE POINT: the transcript is still on screen. The old footer-only budget
    # let the dialog claim every free row, so the command's own echo (and the
    # reply that followed it) vanished behind the dialog entirely.
    ("screen_contains", "s75_open", "Dispatched extension command /budgetsel"),
    # The frame's top border sits directly above the title (one blank row
    # between, as `framed_lines` renders it). A deeper overrun is clamped from
    # the TOP, so this pair is what goes missing first.
    ("screen_regex", "s75_open", r"─{20,}[ ]*\n[ ]*\n[ ]*Budget select"),
    # Moving the cursor keeps both the frame and the transcript.
    ("screen_contains", "s75_moved", "Budget select"),
    ("screen_contains", "s75_moved", "budget-02"),
    ("screen_contains", "s75_moved", "Dispatched extension command /budgetsel"),
    ("screen_regex", "s75_moved", r"─{20,}[ ]*\n[ ]*\n[ ]*Budget select"),
    # Esc reports the cancel and the queue is still queued (the dialog did not
    # consume it).
    ("screen_contains", "s75_cancelled", "budgetsel cancelled"),
    ("screen_not_contains", "s75_cancelled", "Budget select"),
    ("screen_contains", "s75_cancelled", "Steering: " + _QUEUED),
    ("restore_markers",),
]