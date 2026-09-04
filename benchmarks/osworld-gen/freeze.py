#!/usr/bin/env python3
"""Freeze generated OSWorld trajectories into frozen/ (the replay artifact set).

NOTE: frozen/*.steps.jsonl are gitignored (data artifacts, ~550MB). Only
FREEZE.json and the small <id>.meta.json files are tracked. Distribute the
trajectories as a tarball, e.g.:
  tar czf /mnt/disk1/benchmarks/osworld-trajectories-frozen-$(date +%F).tar.gz \
      -C benchmarks/osworld-gen frozen
(benchmarks/trajectory-gen/frozen is tracked because it is only ~300KB; the
OSWorld set is three orders of magnitude larger — different convention.)

Mirrors benchmarks/trajectory-gen/frozen conventions: copies
<id>.steps.jsonl + <id>.meta.json and writes FREEZE.json with provenance,
selection criteria, and per-task stats. When a task has multiple runs the
LATEST run dir wins (out/ holds only full runs; junk/verification dirs are
moved out of out/ — earlier runs may predate tracer fixes).

Run: python3 benchmarks/osworld-gen/freeze.py
"""
import json
import shutil
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUT = HERE / "out"
FROZEN = HERE / "frozen"

CRITERIA = [
    "all 30 generated tasks frozen (no curation; first corpus)",
    "capture completeness verified: gui/exec/read/write/edit all present",
    "task resolution NOT graded (spec R3; deepseek-v4-flash-vision-exp "
    "scores kept as reference only)",
]


def main():
    best = {}  # task_id -> (run_name, meta_path, steps_path); latest run wins
    for run in sorted(OUT.iterdir()):
        if not run.is_dir():
            continue
        for meta_p in run.glob("*.meta.json"):
            m = json.loads(meta_p.read_text())
            steps_p = run / f"{m['task_id']}.steps.jsonl"
            if not steps_p.exists() or steps_p.stat().st_size == 0:
                continue
            best[m["task_id"]] = (run.name, meta_p, steps_p)

    FROZEN.mkdir(exist_ok=True)
    for old in FROZEN.glob("*"):
        if old.suffix in (".jsonl", ".json"):
            old.unlink()  # re-freeze is idempotent
    entries = []
    for tid in sorted(best):
        run_name, meta_p, steps_p = best[tid]
        m = json.loads(meta_p.read_text())
        shutil.copy2(steps_p, FROZEN / f"{tid}.steps.jsonl")
        shutil.copy2(meta_p, FROZEN / f"{tid}.meta.json")
        s = m["steps_stats"]
        result = m.get("result")
        score = result.get("score") if isinstance(result, dict) else result
        entries.append({
            "task_id": tid,
            "source_run": run_name,
            "status": "ok",
            "score_reference": score,
            "steps": s["n_steps"],
            "gui": s["n_gui"],
            "exec": s["n_exec"],
            "read": s["n_read"],
            "write": s["n_write"],
            "edit": s["n_edit"],
            "think_s": s["think_seconds_total"],
        })
    freeze = {
        "source_runs": sorted({e["source_run"] for e in entries}),
        "frozen_at": time.strftime("%Y-%m-%d"),
        "generator": "osworld-gen",
        "model": "deepseek-v4-flash-vision-exp",
        "osworld_v2_release": "v2026.08.08",
        "selection_criteria": CRITERIA,
        "tasks": entries,
    }
    (FROZEN / "FREEZE.json").write_text(json.dumps(freeze, indent=2))
    print(f"froze {len(entries)} trajectories -> {FROZEN}")
    print(f"total steps: {sum(e['steps'] for e in entries):,}")


if __name__ == "__main__":
    main()
