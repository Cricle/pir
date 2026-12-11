#!/usr/bin/env python3
"""Generate the field-campaign facts the site and the docs page quote.

Run from the repository root:

    python -I scripts/perf/field_facts.py            # human table
    python -I scripts/perf/field_facts.py --json     # machine form
    python -I -I scripts/perf/field_facts.py --check # fail when the checked-in
                                                     # JSON is stale

Why this exists: the landing page's evidence block had the campaign's numbers
typed into a TypeScript file, which means every re-run made the page lie until
somebody remembered to re-type them by hand. The numbers were never opinions --
they were already sitting in `report.json` (per-scenario checks, verify outcomes
and status), `qa-report.json` (per-scenario tokens) and the session JSONL files
(per-turn cache usage). This script reads those and writes one JSON file the
front end imports, so a campaign produces the page's content and nothing is
hand-maintained.

Sources, all produced by `scripts/tui_conpty/run_qa_campaign.py`:

  * `out/<campaign>/qa-report.json`   -- token/cache totals per scenario, split
    real (billable) from mock (hermetic, synthetic).
  * `out/tmp-wave*/<wave>/report.json` -- per-scenario pass/fail, the screen
    checks, and the `verify:` outcomes that gated on a file on disk.
  * `out/tmp-wave*/<wave>/<scenario>/agent/sessions/*/*.jsonl` -- per-turn
    `usage` records, which is the only place the cache *curve* exists (the
    report keeps one average, and the average hides the shape).

Plus `ab-full/summary.json` (the hidden-test A/B), when it is present, because
the page shows both comparisons and both must come from a run.

What is deliberately not here: any figure that is not in an artefact. If a
campaign did not run, the JSON says so and the site section renders nothing
rather than a stale number.
"""

from __future__ import annotations

import argparse
import glob
import json
import os
import re
import statistics
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent.parent
OUT = REPO / "scripts" / "tui_conpty" / "out"
TARGET = REPO / "site" / "web" / "src" / "data" / "field-facts.json"


# The screens are painted by a real terminal inside this checkout, so the
# status/provenance rows of the frame carry the absolute path of the scenario's
# agent directory and the branch it was run on. That is the right thing to show
# an operator and the wrong thing to publish: the generated JSON is served on
# the website. Scrubbing happens here, in the generator, so a re-run cannot
# reintroduce it — and `--check` recomputes the same scrub, so a fact file that
# still holds a local path fails the drift gate.
SCRUB_PATTERNS = (
    # The footer's provenance cell: cwd plus branch, e.g.
    # `C:\…\r13_…\agent (fix/print-check-floor-and-…)`. The branch name is
    # elided by the painter itself, so the closing paren may be missing — match
    # to `)` or to the end of the row.
    (
        r"(?:[A-Za-z]:[\\/][^\s()]*|[^\s()]*[\\/]agent)\s*\([^)]*\)?",
        "<agent dir> (<branch>)",
    ),
    # `file: C:\…\…\agent\sessions\x.jsonl` — drop everything but the marker.
    (r"(?:[A-Za-z]:[\\/][^\s|]*|/[^\s|]*)[\\/]agent(?:[\\/][^\s|]*)?", "<agent dir>"),
    # Any remaining absolute path, Windows or POSIX.
    (r"[A-Za-z]:[\\/][^\s|]*", "<path>"),
    (r"/(?:home|Users|c/wp|workspace)/[^\s|]*", "<path>"),
)


def scrub(text: str) -> str:
    """Replace machine-local paths and branch names in one rendered row."""
    for pattern, replacement in SCRUB_PATTERNS:
        text = re.sub(pattern, replacement, text)
    return text


def long(path: str) -> str:
    """Windows needs the extended-length prefix past MAX_PATH."""
    absolute = os.path.abspath(path)
    if os.name != "nt" or absolute.startswith("\\\\"):
        return path
    return "\\\\?\\" + absolute


def load(path: Path) -> dict | None:
    try:
        with open(long(str(path)), encoding="utf-8") as handle:
            return json.load(handle)
    except (OSError, ValueError):
        return None


def latest_campaign() -> Path | None:
    """The newest `out/<campaign>/qa-report.json` that actually reports runs."""
    best: tuple[str, Path] | None = None
    for path in glob.glob(str(OUT / "*" / "qa-report.json")):
        report = load(Path(path))
        if not report or not report.get("rows"):
            continue
        campaign = Path(path).parent.name
        if best is None or campaign > best[0]:
            best = (campaign, Path(path).parent)
    return best[1] if best else None


def wave_reports(campaign_dir: Path) -> list[dict]:
    """Every sibling `tmp-wave*/<wave>/report.json`, de-duplicated per scenario.

    A scenario is retried in a later wave (`r11` ran three times), so the last
    wave to report it wins -- the same rule the campaign summariser uses.
    """
    found: dict[str, dict] = {}
    for path in sorted(glob.glob(str(OUT / "tmp-wave*" / "*" / "report.json"))):
        report = load(Path(path))
        if not report:
            continue
        for scenario in report.get("scenarios") or []:
            name = scenario.get("name")
            if name:
                found[name] = scenario
    return list(found.values())


def per_turn_curve(scenario_dir: Path) -> list[dict]:
    """Sampled per-turn cache usage from a scenario's main session JSONL.

    Returns one entry per assistant message that carried usage, with the
    per-turn hit rate and the cumulative figure at that point.

    Downsampled to at most 14 points, but the *early* turns are always kept:
    the shape this chart exists to show is the first jump (a cold turn, then a
    related follow-up that is almost entirely cached). An evenly spaced stride
    over the whole session drops turn 2 — the single most interesting point —
    so the head is held and only the tail is sampled.
    """
    HEAD = 4
    TAIL = 10
    files = [
        path
        for path in glob.glob(str(scenario_dir / "agent" / "sessions" / "*" / "*.jsonl"))
        if not path.endswith(".foreman.jsonl")
    ]
    if not files:
        return []
    points: list[dict] = []
    input_total = cache_read_total = 0
    for path in files:
        try:
            handle = open(long(path), encoding="utf-8", errors="replace")
        except OSError:
            continue
        with handle:
            for line in handle:
                try:
                    event = json.loads(line)
                except ValueError:
                    continue
                message = event.get("message") or {}
                usage = message.get("usage")
                if not isinstance(usage, dict):
                    continue
                new_input = usage.get("input") or 0
                cache_read = usage.get("cacheRead") or 0
                cache_write = usage.get("cacheWrite") or 0
                denominator = new_input + cache_read + cache_write
                if denominator <= 0:
                    continue
                input_total += new_input
                cache_read_total += cache_read
                points.append(
                    {
                        "turn": len(points) + 1,
                        "turnHit": round(100.0 * cache_read / denominator, 1),
                        "cumulative": round(100.0 * cache_read_total / (input_total + cache_read_total), 1),
                        "input": new_input,
                        "cacheRead": cache_read,
                    }
                )
    if len(points) <= HEAD + TAIL:
        return points
    head = points[:HEAD]
    rest = points[HEAD:]
    stride = (len(rest) - 1) / (TAIL - 1)
    tail = [rest[min(len(rest) - 1, round(index * stride))] for index in range(TAIL)]
    return head + tail


def verify_checks(scenario: dict) -> list[dict]:
    """The `verify:` outcomes of one scenario: the disk-gated assertions."""
    out = []
    for check in scenario.get("checks") or []:
        name = str(check.get("check") or "")
        if not name.startswith("verify:"):
            continue
        out.append(
            {
                "name": name[len("verify:"):],
                "ok": bool(check.get("ok")),
                "detail": str(check.get("detail") or ""),
            }
        )
    return out


def screens(scenario_dir: Path) -> dict[str, list[str]]:
    """Named screen snapshots, trimmed to their last non-empty rows.

    A snapshot file is the whole painted grid as `NNN| text` rows. For a page we
    want the tail (the part that carries the band/panel/footer) with the gutter
    and the trailing blank rows removed, so the frames are what a reader sees
    rather than a 40-row scroll box.
    """
    found: dict[str, list[str]] = {}
    for path in sorted(glob.glob(str(scenario_dir / "*.screen.txt"))):
        name = Path(path).name[: -len(".screen.txt")]
        try:
            text = open(long(path), encoding="utf-8", errors="replace").read()
        except OSError:
            continue
        rows = []
        for line in text.splitlines():
            gutter, sep, body = line.partition("|")
            if not sep or not gutter.strip().isdigit():
                continue
            body = body.rstrip()
            body = scrub(body)
            if len(body) > 100:
                body = body[:99] + "…"
            rows.append(body)
        while rows and not rows[-1].strip():
            rows.pop()
        if rows:
            found[name] = rows[-16:]
    return found


def build(campaign_dir: Path) -> dict:
    report = load(campaign_dir / "qa-report.json") or {}
    meta = report.get("meta") or {}
    totals = report.get("totals") or {}
    rows = {row.get("scenario"): row for row in report.get("rows") or []}
    scenarios = wave_reports(campaign_dir)

    real = [scenario for scenario in scenarios if (rows.get(scenario.get("name")) or {}).get("real")]
    mock = [scenario for scenario in scenarios if not (rows.get(scenario.get("name")) or {}).get("real")]

    waves: list[dict] = []
    for scenario in scenarios:
        row = rows.get(scenario.get("name")) or {}
        waves.append(
            {
                "scenario": scenario.get("name"),
                "wave": row.get("wave"),
                "real": bool(row.get("real")),
                "status": scenario.get("status"),
                "artifact": scenario.get("artifact_status"),
                "exit_code": (scenario.get("result") or {}).get("exit_code"),
                "checks": len(scenario.get("checks") or []),
                "failed": [
                    str(check.get("check"))
                    for check in scenario.get("checks") or []
                    if not check.get("ok")
                ],
                "verify": verify_checks(scenario),
                "tokens": (row.get("tokens") or {}).get("combined"),
                "main": (row.get("tokens") or {}).get("main"),
            }
        )

    # The cache curve comes from the scenario that exists to produce one.
    curve_source = None
    for scenario in scenarios:
        row = rows.get(scenario.get("name")) or {}
        if not row.get("real"):
            continue
        turns = ((row.get("tokens") or {}).get("main") or {}).get("turns") or 0
        if turns >= 10:
            candidate = per_turn_curve(Path(scenario.get("dir") or ""))
            if len(candidate) > len(curve_source[1] if curve_source else []):
                curve_source = (scenario.get("name"), candidate)

    # Three frames that tell the whole composition in order.
    frames_spec = [
        ("r13_panel", "plan panel: awaiting approval"),
        ("r13_dialog", "the approval dialog"),
        ("r13_executed", "executed and verified"),
    ]
    frames: list[dict] = []
    by_name = {scenario.get("name"): scenario for scenario in scenarios}
    combo = by_name.get("r13_real_combo_plan_panel")
    if combo:
        shots = screens(Path(combo.get("dir") or ""))
        for key, caption in frames_spec:
            if shots.get(key):
                frames.append({"id": key, "caption": caption, "lines": shots[key]})

    ab_path = REPO.parent / "tools" / "tmp" / "ab-full" / "summary.json"
    ab = load(ab_path) or load(REPO / "ab-full" / "summary.json")
    quality = None
    quality_report = load(ab_path.parent / "report.json") if ab else None
    if ab:
        legs = ab.get("legs") or {}
        quality = {
            "comparable": bool(ab.get("comparable")),
            "fixtureOk": bool((ab.get("fixtureCheck") or {}).get("ok")),
            "model": ab.get("model"),
            "generatedAt": ab.get("generatedAt"),
            "pir": legs.get("pir"),
            "pi": legs.get("pi"),
            "tasks": [
                {
                    "task": row.get("task"),
                    "label": row.get("label"),
                    "score": row.get("score"),
                    "passed": row.get("passed"),
                    "total": row.get("total"),
                    "wallMs": row.get("wallMs"),
                    "tokens": row.get("tokens"),
                    "peakRssMb": row.get("peakRssMb"),
                    "turns": row.get("turns"),
                    "stallFree": row.get("stallFree"),
                    "modelCalled": row.get("modelCalled"),
                }
                for row in (quality_report or [])
            ],
        }

    return {
        "generated_at": meta.get("finished") or "",
        "campaign_id": campaign_dir.name,
        "provider": meta.get("provider"),
        "model": meta.get("model"),
        "waves_run": meta.get("waves") or [],
        "score": {
            "passed": sum(1 for scenario in scenarios if scenario.get("status") == "PASS"),
            "total": len(scenarios),
            "real": len(real),
            "mock": len(mock),
            "artifact_gated": sum(1 for scenario in real if verify_checks(scenario)),
        },
        "scenarios": waves,
        "totals": {
            "real_main": totals.get("real_main"),
            "children": totals.get("children"),
            "real_grand": totals.get("real_grand"),
            "mock_main": totals.get("mock_main"),
            "real_tools": totals.get("real_tools"),
            "real_subagents": totals.get("real_subagents"),
            "child_runs": totals.get("child_runs"),
        },
        "cache_curve": {
            "scenario": curve_source[0] if curve_source else None,
            "points": curve_source[1] if curve_source else [],
        },
        "frames": frames,
        "quality_ab": quality,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", action="store_true", help="print instead of writing")
    parser.add_argument("--check", action="store_true", help="fail when the written file is stale")
    args = parser.parse_args()

    campaign = latest_campaign()
    if campaign is None:
        print("no campaign with rows under scripts/tui_conpty/out/; run a campaign first", file=sys.stderr)
        return 2
    facts = build(campaign)

    if args.json:
        print(json.dumps(facts, indent=2, ensure_ascii=False))
        return 0

    rendered = json.dumps(facts, indent=2, ensure_ascii=False) + "\n"
    existing = TARGET.read_text(encoding="utf-8") if TARGET.exists() else ""
    if args.check:
        if existing != rendered:
            print(f"FAIL {TARGET.relative_to(REPO)} is stale; re-run "
                  f"python -I scripts/perf/field_facts.py", file=sys.stderr)
            return 1
        print(f"field facts: OK ({facts['score']['passed']}/{facts['score']['total']})")
        return 0

    TARGET.parent.mkdir(parents=True, exist_ok=True)
    TARGET.write_text(rendered, encoding="utf-8")
    score = facts["score"]
    print(f"wrote {TARGET.relative_to(REPO)} from {campaign.name}")
    print(f"  scenarios {score['passed']}/{score['total']} pass "
          f"({score['real']} real, {score['mock']} hermetic, "
          f"{score['artifact_gated']} disk-gated)")
    curve = facts["cache_curve"]["points"]
    if curve:
        print(f"  cache curve {len(curve)} points from {facts['cache_curve']['scenario']} "
              f"-> {curve[-1]['cumulative']}% cumulative")
    if facts["quality_ab"]:
        print(f"  quality A/B present ({facts['quality_ab']['model']})")
    else:
        print("  quality A/B absent (no summary.json); the site renders no quality table")
    return 0


if __name__ == "__main__":
    sys.exit(main())