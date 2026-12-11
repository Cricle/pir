#!/usr/bin/env python3
"""Real-machine check for the plan of record: the file contract, not the UI.

The interactive surface (`/mode plan`, `submit_plan`, `/plan panel`) needs a
model behind it, but the durable artefact has a contract of its own that can be
exercised against the real on-disk format:

  * a plan written by `PlanFile::write` reads back byte-identically,
  * the sidecar name is `<session>.plan.json` beside the transcript,
  * step order and status survive the round trip,
  * a newer `version` is refused instead of guessed at,
  * a plan written before `tasks` existed still loads,
  * the state machine ignores an unrecognized status (never claims done).

Build the probe with:

    cargo build -p pir-builtin-mode --example plan_probe

then run `python -I scripts/plan_live_check.py <path-to-plan_probe>` from the
repo root. The probe path defaults to `target/debug/examples/plan_probe`, so a
build that used another target directory (`--target-dir target-alt`, the
Windows-GNU setup) has to pass the path explicitly.
"""

import json
import os
import subprocess
import sys
import tempfile


def run(probe, *args):
    proc = subprocess.run([probe, *args], capture_output=True, text=True)
    if proc.returncode != 0:
        sys.exit(f"probe failed ({proc.returncode}): {proc.stderr}")
    return proc.stdout.strip()


def main():
    probe = sys.argv[1] if len(sys.argv) > 1 else "target/debug/examples/plan_probe"
    if not os.path.exists(probe):
        sys.exit(f"missing probe binary: {probe}")

    with tempfile.TemporaryDirectory(prefix="pir-plan-live-") as tmp:
        session = os.path.join(tmp, "sess.jsonl")
        sidecar = session + ".plan.json"

        # 1. write, then read back through the real code path.
        written = run(probe, "write", session)
        assert written == sidecar, f"sidecar path drifted: {written}"
        assert os.path.exists(sidecar), "the plan file was not written"
        raw = json.load(open(sidecar, encoding="utf-8"))
        assert raw["version"] == 1, raw
        assert [t["subject"] for t in raw["tasks"]] == [
            "split the plugin",
            "give plan a panel",
            "update the docs",
        ], raw
        assert raw["verification"] == ["cargo test", "cargo clippy"], raw
        print("ok  write -> <.session>.plan.json with ordered tasks")

        # 2. the read path returns the same plan, progress included.
        summary = json.loads(run(probe, "read", session))
        assert summary["progress"] == [1, 3], summary
        assert summary["approval"] == "plan-7", summary
        print("ok  read -> progress 1/3, approval preserved")

        # 3. an unknown status must read as pending, never as done.
        garbled = dict(raw)
        garbled["tasks"] = [
            {"id": 1, "subject": "split the plugin", "status": "DONE"},
            {"id": 2, "subject": "give plan a panel", "status": "weird"},
        ]
        json.dump(garbled, open(sidecar, "w", encoding="utf-8"))
        summary = json.loads(run(probe, "read", session))
        assert summary["progress"] == [0, 2], summary
        print("ok  unknown status reads as pending (0/2)")

        # 4. a newer version is refused, not read as if it were v1.
        json.dump({"version": 99, "plan": "from the future", "tasks": []},
                  open(sidecar, "w", encoding="utf-8"))
        refused = run(probe, "read", session)
        assert refused.startswith("refused"), refused
        assert "newer" in refused, refused
        print("ok  version 99 refused:", refused[:60])

        # 5. a pre-`tasks` plan still loads.
        json.dump({"version": 1, "plan": "do the thing",
                   "verification": ["cargo test"]},
                  open(sidecar, "w", encoding="utf-8"))
        summary = json.loads(run(probe, "read", session))
        assert summary["progress"] == [0, 0], summary
        assert summary["plan"] == "do the thing", summary
        print("ok  legacy plan without `tasks` still loads")

        # 6. a missing file is absent, not an error.
        os.unlink(sidecar)
        assert run(probe, "read", session) == "absent"
        print("ok  missing plan is absent, not an error")

    print("\nreal-machine plan check: OK")


if __name__ == "__main__":
    main()