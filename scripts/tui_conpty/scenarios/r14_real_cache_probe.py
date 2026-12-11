# -*- coding: utf-8 -*-
# REAL-PROVIDER prompt-cache probe. Two related turns on one session:
#   turn 1 builds a moderately large, unique context in the prompt;
#   turn 2 asks a follow-up that re-sends that same context as the prompt prefix.
# The openai-responses gateway the mz relay fronts reports cacheRead/cacheWrite,
# so turn 2's /session should show a higher "Cached:" count and hit-rate than
# turn 1's. The pass gate is only that /session reaches the Tokens block on both
# snaps; the actual hit-rate curve is extracted from the session JSONL by the
# campaign summariser (machine-readable, not screen-scraped).
NAME = "r14_real_cache_probe"
NEEDS_REAL_PROVIDER = True
OFFLINE = False
TIMEOUT = 300

_CTX = (
    "For the rest of this session, treat the following as the fixed project "
    "brief and remember it. The project is called ORBITAL. It has modules: "
    "ingest, normalize, enrich, score, publish. Ingest reads JSONL; normalize "
    "dedupes by id; enrich joins a lookup table; score applies weights "
    "w1=0.4,w2=0.35,w3=0.25; publish writes Parquet. The canonical id field is "
    "'record_id'. The retention window is 30 days. Owners: ingest=ana, "
    "normalize=bo, enrich=cy, score=di, publish=el. The deployment target is a "
    "single region 'eu-west'. The SLA is p99 under 250ms for score. "
)

OPS = [
    ("wait_quiet", 4),
    ("log", "turn 1: establish a large fixed context"),
    (
        "send",
        ("Here is the project brief. " + _CTX +
         " Acknowledge in one short sentence and say the score weights.\r").encode(),
    ),
    ("wait", 30.0),
    ("wait_quiet", 10),
    ("send", b"/session\r"),
    ("wait", 3.0),
    ("snap", "r14_t1_session"),
    ("send", b"\x7f" * 20),
    ("wait", 0.5),
    ("log", "turn 2: follow-up that resends the same context prefix"),
    (
        "send",
        b"Using the ORBITAL brief above, list each module with its owner on one "
        b"line, and state the p99 SLA. Keep it short.\r",
    ),
    ("wait", 30.0),
    ("wait_quiet", 10),
    ("send", b"/session\r"),
    ("wait", 3.0),
    ("snap", "r14_t2_session"),
    ("send", b"/quit\r"),
]

CHECKS = [
    # Both /session snapshots reached the Tokens block (the machine source of
    # truth is the JSONL, read by the campaign summariser).
    ("screen_contains", "r14_t1_session", "Tokens"),
    ("screen_contains", "r14_t1_session", "Input:"),
    ("screen_contains", "r14_t2_session", "Tokens"),
    ("screen_contains", "r14_t2_session", "Input:"),
    ("restore_markers",),
]
