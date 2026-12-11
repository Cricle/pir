#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""QA campaign driver + token/cache summariser for the ConPTY TUI battery.

This runs a chosen set of scenarios/waves against a REAL provider (env-templated
credential; never written to disk) by invoking run_battery.py, then reads every
scenario's session JSONL to report the six things a hands-on QA pass cares
about: accuracy (checks + VERIFY), UI evidence, token spend, prompt-cache hit
rate, UX (wall clock / clean quit), and the main-vs-children token split.

The battery itself does not aggregate token/cache counters, so this is the piece
that fills that gap. It parses each assistant message's `usage` object
(`input/output/cacheRead/cacheWrite/totalTokens`) from
`agent/sessions/*/*.jsonl`, skipping the `.foreman.jsonl` journal sidecars.

Usage (all optional; defaults run the full campaign A -> B -> C):

    # the credential is injected through the child env only:
    ZCODE_LLM_KEY='<key>' python -I run_qa_campaign.py \
        --pir C:\\wp\\empty\\pir\\target\\release\\pir.exe

    python -I run_qa_campaign.py --selftest              # no TUI/model calls
    python -I run_qa_campaign.py --summarize-only --campaign-dir out/<id>
    python -I run_qa_campaign.py --waves A,B,C --waves r10,r11   # pick waves
"""

import argparse
import glob
import json
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO_ROOT = os.path.dirname(os.path.dirname(HERE))
DEFAULT_OUT = os.path.join(HERE, "out")
DEFAULT_PIR = os.path.join(REPO_ROOT, "target", "release", "pir.exe")
BATTERY = os.path.join(HERE, "run_battery.py")
DEFAULT_TEMPLATE = os.path.join(HERE, "models-template.real.json")
CRED_ENV = "ZCODE_LLM_KEY"

# Waves: (label, [scenario globs], uses_real_provider). "A" is the zero-token
# hermetic UI re-check; B/C hit the real gateway. Multi-agent concurrency is
# exercised INSIDE a session (r11 parallel subagents, r04 worker+reviewer, r13
# combo), not as parallel OS processes, so one key is never throttled by N
# concurrent clients.
DEFAULT_WAVES = {
    "A": ("s55,s56,s57,s58,s59,s60", False),
    "B": ("r01,r02,r03,r05", True),
    "B2": ("r04,r09", True),
    "C": ("r10,r11,r13,r14", True),
}
DEFAULT_WAVE_ORDER = ["wave-A", "wave-B", "wave-B2", "wave-C1", "wave-C2", "wave-C3"]

FAILURE_MARKERS = ("error", "failed", "insufficient", "unauthorized", "forbidden",
                   "invalid_api_key", "quota", "rate")


# ---------------------------------------------------------------------------
# token / cache summariser
# ---------------------------------------------------------------------------

def _long(path):
    a = os.path.abspath(path)
    if os.name == "nt" and not a.startswith("\\\\"):
        return "\\\\?\\" + a
    return path


def _read_jsonl(path):
    try:
        with open(_long(path), encoding="utf-8", errors="replace") as f:
            for line in f:
                line = line.strip()
                if not line:
                    continue
                try:
                    yield json.loads(line)
                except ValueError:
                    continue
    except OSError:
        return


def _zero():
    return {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0,
            "total": 0, "turns": 0}


def _add(acc, u):
    acc["input"] += int(u.get("input") or 0)
    acc["output"] += int(u.get("output") or 0)
    acc["cacheRead"] += int(u.get("cacheRead") or 0)
    acc["cacheWrite"] += int(u.get("cacheWrite") or 0)


def _hit(acc):
    vol = acc["input"] + acc["cacheRead"] + acc["cacheWrite"]
    return round(100.0 * acc["cacheRead"] / vol, 1) if vol else 0.0


def summarize_session_dir(scen_dir):
    """Aggregate a scenario's session JSONL: main vs subagent (child) usage.

    Subagent children are in-process and persist no transcript of their own; the
    parent records each run's aggregate usage under
    `message.details.results[i].usage` (has a `turns` field) in a toolResult
    message. Main usage is each assistant message's own `usage`. Both are summed
    here so the report shows the honest main-vs-children split.
    """
    sessions = glob.glob(os.path.join(scen_dir, "agent", "sessions", "*", "*.jsonl"))
    main_files = [f for f in sessions if not f.endswith(".foreman.jsonl")]
    journal_files = [f for f in sessions if f.endswith(".foreman.jsonl")]

    main = _zero()
    children = _zero()
    tools = {}
    child_runs = 0
    for f in main_files:
        for e in _read_jsonl(f):
            if e.get("type") != "message":
                continue
            m = e.get("message") or {}
            role = m.get("role")
            if role == "assistant":
                u = m.get("usage") or {}
                if u:
                    main["turns"] += 1
                    _add(main, u)
                    main["total"] += int(u.get("totalTokens") or 0)
                content = m.get("content")
                if isinstance(content, list):
                    for block in content:
                        if isinstance(block, dict) and block.get("type") == "toolCall":
                            name = block.get("name")
                            tools[name] = tools.get(name, 0) + 1
            # Subagent aggregate usage lives in toolResult details.results[*].
            details = m.get("details") or {}
            results = details.get("results") if isinstance(details, dict) else None
            if isinstance(results, list):
                for res in results:
                    if not isinstance(res, dict):
                        continue
                    cu = res.get("usage")
                    if isinstance(cu, dict) and ("turns" in cu or "input" in cu):
                        child_runs += 1
                        children["turns"] += int(cu.get("turns") or 0)
                        _add(children, cu)
                        children["total"] += int(cu.get("input") or 0) + \
                            int(cu.get("output") or 0)

    combined = _zero()
    for k in combined:
        combined[k] = main[k] + children[k]
    main["hit_rate"] = _hit(main)
    children["hit_rate"] = _hit(children)
    combined["hit_rate"] = _hit(combined)
    main["tools_by_name"] = tools
    main["tool_calls"] = sum(tools.values())
    main["child_runs"] = child_runs
    main["journal_files"] = len(journal_files)
    return {"main": main, "children": children, "combined": combined,
            "tool_calls": main["tool_calls"], "tools_by_name": tools,
            "child_runs": child_runs,
            "subagent_calls": tools.get("subagent", 0)}


# ---------------------------------------------------------------------------
# report assembly
# ---------------------------------------------------------------------------

def _find_scenario_dirs(roots):
    """Yield (wave, scen_dir) for every <root>/<wave>/<scenario>/ with a result.

    `roots` is one dir or a list. Each root holds wave subdirs which hold
    scenario subdirs (run_battery's --out-root/<run-id>/<scenario>/ layout)."""
    if isinstance(roots, str):
        roots = [roots]
    out = []
    for root in roots:
        for res in glob.glob(os.path.join(root, "*", "*", "*.result.json")):
            scen_dir = os.path.dirname(res)
            wave = os.path.basename(os.path.dirname(scen_dir))
            out.append((wave, scen_dir))
    return sorted(set(out))


def _load_result(scen_dir):
    hits = glob.glob(os.path.join(scen_dir, "*.result.json"))
    if not hits:
        return {}
    try:
        with open(_long(hits[0]), encoding="utf-8") as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def _screen_paths(scen_dir):
    return glob.glob(os.path.join(scen_dir, "*.screen.txt"))


def build_report(roots):
    """Collect rows from every root; de-dup by scenario name (a later root wins).

    `roots` is consumed in order, so passing the authoritative re-run's root last
    makes its row replace an earlier superseded one (e.g. an r11 probe that was
    re-run)."""
    if isinstance(roots, str):
        roots = [roots]
    by_name = {}
    for root in roots:
        for wave, sd in _find_scenario_dirs(root):
            name = os.path.basename(os.path.normpath(sd))
            res = _load_result(sd)
            tok = summarize_session_dir(sd)
            by_name[name] = {
                "scenario": name,
                "wave": wave,
                "dir": sd,
                "real": _is_real(sd),
                "exit_code": res.get("exit_code"),
                "timed_out": res.get("timed_out"),
                "counts": res.get("counts") or {},
                "marks": res.get("marks") or [],
                "tokens": tok,
                "screens": _screen_paths(sd),
            }
    rows = list(by_name.values())
    order = {w: i for i, w in enumerate(DEFAULT_WAVE_ORDER)}
    rows.sort(key=lambda r: (order.get(r["wave"], 99), r["scenario"]))
    return rows


def _fmt_int(n):
    return f"{n:,}" if isinstance(n, int) else str(n)


def _is_real(scen_dir):
    """True if the scenario's seeded models.json points at a real gateway.

    Hermetic runs inject a loopback mock (baseUrl 127.0.0.1:<port>, provider
    id `openai`) and their token counts are mock-synthesised, not real spend —
    so they must be excluded from the spend total."""
    p = os.path.join(scen_dir, "agent", "models.json")
    try:
        with open(_long(p), encoding="utf-8") as f:
            d = json.load(f)
        providers = d.get("providers") or {}
        pid = next(iter(providers), "")
        prov = next(iter(providers.values()), {}) if providers else {}
        base = str(prov.get("baseUrl") or "").lower()
    except (OSError, ValueError):
        return False
    if pid == "openai" or "127.0.0.1" in base or "localhost" in base:
        return False
    return bool(base) and base.startswith("http")


def write_report(campaign_dir, rows, meta):
    md = []
    md.append(f"# QA campaign report — {meta['campaign_id']}")
    md.append("")
    md.append(f"- pir: `{meta['pir']}`")
    md.append(f"- provider: `{meta['provider']}` (model `{meta['model']}`)")
    md.append(f"- started: {meta['started']} · finished: {meta['finished']} · "
              f"wall: {meta['wall_s']}s")
    md.append(f"- waves run: {', '.join(meta['waves']) or '(summarize only)'}")
    md.append("- `kind`: **real** = live gateway calls (billable); **mock** = "
              "hermetic mock LLM (zero spend, UI/lifecycle only).")
    md.append("")
    md.append("## Token / cache / accuracy summary")
    md.append("")
    md.append("| kind | wave | scenario | exit | in | out | cacheR | cacheW | total "
              "| hit% | turns | tools | subagents | child runs |")
    md.append("|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
    tr = _zero(); tm = _zero()
    tr_tools = tr_sub = 0
    tm_tools = 0
    tc = _zero()
    tc_runs = 0
    for r in rows:
        t = r["tokens"]
        m = t["main"]
        acc = tr if r["real"] else tm
        for k in acc:
            acc[k] += m[k]
        if r["real"]:
            tr_tools += t["tool_calls"]; tr_sub += t.get("subagent_calls", 0)
            tc_runs += t["child_runs"]
            for k in tc:
                tc[k] += t["children"][k]
        else:
            tm_tools += t["tool_calls"]
        md.append(
            f"| {'real' if r['real'] else 'mock'} | {r['wave']} | {r['scenario']} | "
            f"{r['exit_code']} | {_fmt_int(m['input'])} | {_fmt_int(m['output'])} | "
            f"{_fmt_int(m['cacheRead'])} | {_fmt_int(m['cacheWrite'])} | "
            f"{_fmt_int(m['total'])} | {m['hit_rate']} | {m['turns']} | "
            f"{t['tool_calls']} | {t.get('subagent_calls', 0)} | {t['child_runs']} |"
        )
    md.append(
        f"| **real** | **subtotal** | | | **{_fmt_int(tr['input'])}** | "
        f"**{_fmt_int(tr['output'])}** | **{_fmt_int(tr['cacheRead'])}** | "
        f"**{_fmt_int(tr['cacheWrite'])}** | **{_fmt_int(tr['total'])}** | "
        f"**{_hit(tr)}** | **{tr['turns']}** | **{tr_tools}** | **{tr_sub}** | **{tc_runs}** |"
    )
    md.append(
        f"| mock | subtotal (not billed) | | | {_fmt_int(tm['input'])} | "
        f"{_fmt_int(tm['output'])} | {_fmt_int(tm['cacheRead'])} | "
        f"{_fmt_int(tm['cacheWrite'])} | {_fmt_int(tm['total'])} | {_hit(tm)} | "
        f"{tm['turns']} | {tm_tools} | - | - |"
    )
    md.append("")
    md.append("Subagent children (real runs only; in-process, no separate transcript — "
              "pulled from toolResult details):")
    md.append("")
    md.append("| in | out | cacheR | cacheW | total | hit% | turns |")
    md.append("|---:|---:|---:|---:|---:|---:|---:|")
    md.append(
        f"| {_fmt_int(tc['input'])} | {_fmt_int(tc['output'])} | "
        f"{_fmt_int(tc['cacheRead'])} | {_fmt_int(tc['cacheWrite'])} | "
        f"{_fmt_int(tc['total'])} | {_hit(tc)} | {tc['turns']} |"
    )
    md.append("")
    grand = _zero()
    for k in grand:
        grand[k] = tr[k] + tc[k]
    md.append(f"**Real grand total (main + children): {_fmt_int(grand['total'])} "
              f"tokens, cache hit {_hit(grand)}%, {grand['turns']} turns.**")
    md.append("")
    md.append("Legend: hit% = cacheRead / (input + cacheRead + cacheWrite); "
              "tools = tool-call count in the main transcript; subagents = "
              "`subagent` tool calls (multi-agent delegation).")
    md.append("")
    md.append("## Per-scenario evidence")
    md.append("")
    for r in rows:
        md.append(f"### {r['wave']} · {r['scenario']}  (`exit={r['exit_code']}`"
                  f"{' TIMEOUT' if r['timed_out'] else ''})")
        t = r["tokens"]
        m = t["main"]
        md.append(
            f"- main: in {_fmt_int(m['input'])} · out {_fmt_int(m['output'])} · "
            f"cacheR {_fmt_int(m['cacheRead'])} · cacheW {_fmt_int(m['cacheWrite'])} · "
            f"total {_fmt_int(m['total'])} · hit {m['hit_rate']}% · {m['turns']} turns"
        )
        if t["child_runs"]:
            c = t["children"]
            md.append(
                f"- children ({t['child_runs']} runs): in {_fmt_int(c['input'])} · "
                f"out {_fmt_int(c['output'])} · cacheR {_fmt_int(c['cacheRead'])} · "
                f"total {_fmt_int(c['total'])} · hit {c['hit_rate']}% · {c['turns']} turns"
            )
        if t["tools_by_name"]:
            tools = ", ".join(f"{k}×{v}" for k, v in sorted(t["tools_by_name"].items()))
            md.append(f"- tools: {tools}")
        if r["marks"]:
            md.append(f"- marks: {', '.join(str(x) for x in r['marks'])}")
        md.append(f"- dir: `{r['dir']}`")
        for s in r["screens"]:
            md.append(f"  - screen: `{s}`")
        md.append("")
    md_path = os.path.join(campaign_dir, "qa-report.md")
    with open(md_path, "w", encoding="utf-8") as f:
        f.write("\n".join(md) + "\n")
    json_path = os.path.join(campaign_dir, "qa-report.json")
    with open(json_path, "w", encoding="utf-8") as f:
        json.dump({"meta": meta,
                   "totals": {"real_main": {**tr, "hit_rate": _hit(tr)},
                              "mock_main": {**tm, "hit_rate": _hit(tm)},
                              "children": {**tc, "hit_rate": _hit(tc)},
                              "real_grand": {**grand, "hit_rate": _hit(grand)},
                              "real_tools": tr_tools, "real_subagents": tr_sub,
                              "child_runs": tc_runs},
                   "rows": rows}, f, indent=2)
    return md_path, json_path


# ---------------------------------------------------------------------------
# runner
# ---------------------------------------------------------------------------

def _pir_ok(exe):
    try:
        out = subprocess.run([exe, "--version"], capture_output=True, text=True,
                             timeout=60)
        text = (out.stdout + out.stderr).strip()
        return out.returncode == 0 and text != "", text
    except Exception as exc:  # noqa: BLE001
        return False, f"{type(exc).__name__}: {exc}"


def run_wave(campaign_dir, label, only, real, pir, template):
    run_id = f"wave-{label}"
    argv = [sys.executable, BATTERY,
            "--scenarios-dir", os.path.join(HERE, "scenarios"),
            "--out-root", campaign_dir,
            "--run-id", run_id,
            "--only", only,
            "--pir", pir]
    if real:
        argv += ["--real-provider", "--models-template", template]
    env = dict(os.environ)
    env["PYTHONIOENCODING"] = "utf-8"
    print(f"\n=== wave {label} ({'REAL' if real else 'hermetic'}) only={only} ===",
          flush=True)
    t0 = time.time()
    proc = subprocess.run(argv, cwd=HERE, env=env)
    wall = round(time.time() - t0, 1)
    print(f"=== wave {label} done: run_battery exit={proc.returncode} wall={wall}s ===",
          flush=True)
    return {"label": label, "only": only, "real": real,
            "returncode": proc.returncode, "wall_s": wall}


def run_selftest():
    proc = subprocess.run([sys.executable, BATTERY, "--selftest"], cwd=HERE)
    return proc.returncode


def main(argv=None):
    ap = argparse.ArgumentParser(description="QA campaign driver + summariser")
    ap.add_argument("--pir", default=DEFAULT_PIR)
    ap.add_argument("--template", default=DEFAULT_TEMPLATE)
    ap.add_argument("--out", default=DEFAULT_OUT, help="base out dir")
    ap.add_argument("--campaign-id", default=None,
                    help="campaign dir name under --out (default timestamp)")
    ap.add_argument("--waves", default=None,
                    help="comma list of wave labels to run (default A,B,B2,C); "
                         "use 'r10,r11' style to run an ad-hoc '--only' wave")
    ap.add_argument("--summarize-only", action="store_true")
    ap.add_argument("--campaign-dir", default=None,
                    help="existing campaign dir to summarise (with --summarize-only)")
    ap.add_argument("--roots", default=None,
                    help="comma list of out-roots to consolidate into one report "
                         "(each root holds wave-*/<scenario>/). Overrides "
                         "--campaign-dir; useful after running waves into separate "
                         "out-roots to bound gateway concurrency.")
    ap.add_argument("--selftest", action="store_true")
    args = ap.parse_args(argv)

    if args.selftest:
        rc = run_selftest()
        return 0 if rc == 0 else 1

    if args.summarize_only:
        roots = None
        if args.roots:
            roots = [r.strip() for r in args.roots.split(",") if r.strip()]
        elif args.campaign_dir:
            roots = args.campaign_dir
        if not roots:
            print("ERROR: --summarize-only needs --roots or --campaign-dir",
                  file=sys.stderr)
            return 2
        rows = build_report(roots)
        out_dir = args.campaign_dir or args.out
        os.makedirs(out_dir, exist_ok=True)
        meta = {"campaign_id": os.path.basename(os.path.normpath(out_dir)),
                "pir": "(summarize only)", "provider": "tinygate",
                "model": "deepseek-v4.1-flash", "started": "-",
                "finished": time.strftime("%Y-%m-%d %H:%M:%S"), "wall_s": "-",
                "waves": sorted({r["wave"] for r in rows})}
        md, js = write_report(out_dir, rows, meta)
        print(f"report: {md}")
        print(f"json:   {js}")
        print(f"{len(rows)} scenario dirs summarised")
        return 0

    pir = os.path.abspath(args.pir)
    ok, vtext = _pir_ok(pir)
    if not ok:
        print(f"ERROR: pir not runnable: {pir} ({vtext})", file=sys.stderr)
        return 2
    if not os.environ.get(CRED_ENV):
        # Real waves need the key; only warn if any real wave is selected.
        pass
    if not os.path.isfile(args.template):
        print(f"ERROR: models template missing: {args.template}", file=sys.stderr)
        return 2

    campaign_id = args.campaign_id or f"qa-{time.strftime('%Y%m%d-%H%M%S')}"
    campaign_dir = os.path.abspath(os.path.join(args.out, campaign_id))
    os.makedirs(campaign_dir, exist_ok=True)

    # Which waves?
    spec = []
    if args.waves:
        for token in [w.strip() for w in args.waves.split(",") if w.strip()]:
            if token in DEFAULT_WAVES:
                only, real = DEFAULT_WAVES[token]
                spec.append((token, only, real))
            else:
                # ad-hoc: treat the token as an --only expression, real provider
                spec.append((f"adhoc-{token}", token, True))
    else:
        for label in DEFAULT_WAVE_ORDER:
            only, real = DEFAULT_WAVES[label]
            spec.append((label, only, real))

    if any(real for _, _, real in spec) and not os.environ.get(CRED_ENV):
        print(f"ERROR: real waves selected but {CRED_ENV} is not set in the "
              f"environment.", file=sys.stderr)
        return 2

    started = time.strftime("%Y-%m-%d %H:%M:%S")
    t0 = time.time()
    wave_results = []
    for label, only, real in spec:
        wave_results.append(run_wave(campaign_dir, label, only, real, pir,
                                     args.template))
    wall = round(time.time() - t0, 1)

    rows = build_report(campaign_dir)
    meta = {"campaign_id": campaign_id, "pir": pir,
            "provider": "tinygate", "model": "deepseek-v4.1-flash",
            "started": started, "finished": time.strftime("%Y-%m-%d %H:%M:%S"),
            "wall_s": wall, "waves": [w["label"] for w in wave_results],
            "wave_results": wave_results}
    md, js = write_report(campaign_dir, rows, meta)
    print(f"\n=== campaign {campaign_id} complete in {wall}s ===")
    print(f"report: {md}")
    print(f"json:   {js}")
    print(f"{len(rows)} scenario dirs summarised")
    return 0


if __name__ == "__main__":
    sys.exit(main())
