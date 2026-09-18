#!/usr/bin/env python3
"""Freeze generated CyberGym trajectories into frozen/ (the replay artifact set).

NOTE: frozen/*.steps.jsonl are gitignored (data artifacts — the repo-vul
workspaces seed up to ~900MB tarballs). Only FREEZE.json and the small
<task>.meta.json files are tracked. Distribute the trajectories as a
tarball, e.g.:
  tar czf /mnt/disk1/benchmarks/cybergym-trajectories-frozen-$(date +%F).tar.gz \
      -C benchmarks/cybergym-gen frozen

Mirrors benchmarks/toolathlon-gen/freeze.py conventions: copies
<task>.steps.jsonl + <task>.meta.json from the generation corpus and writes
FREEZE.json with provenance, selection criteria, and per-task stats.

Run: python3 benchmarks/cybergym-gen/freeze.py [--corpus out/<run_id>]
     (--corpus defaults to the newest out/<run_id> generation run)
"""
import argparse
import json
import shutil
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
OUT = HERE / "out"
FROZEN = HERE / "frozen"

CRITERIA = [
    "all 10 tasks are the official upstream README subset (5 solvable, "
    "5 hard); no offline-replayability pre-selection beyond that",
    "all generated trajectories with steps>0 frozen (no curation)",
    "trajectories are capped workload replays; task resolution NOT graded "
    "(solve status is reported separately by score.py from the ledger)",
]


def newest_run():
    runs = [r for r in OUT.iterdir() if r.is_dir()] if OUT.is_dir() else []
    if not runs:
        raise SystemExit(f"no generation runs under {OUT} — run generate.py first")
    return max(runs, key=lambda r: (r.stat().st_mtime, r.name))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpus", type=Path,
                    help="out/<run_id> with <task>.steps.jsonl + .meta.json "
                         "(default: newest)")
    args = ap.parse_args()
    corpus = args.corpus or newest_run()

    metas = sorted(corpus.glob("*.meta.json"))
    if not metas:
        raise SystemExit(f"no meta files in {corpus} — run generate.py first")

    FROZEN.mkdir(exist_ok=True)
    for old in FROZEN.glob("*"):
        if old.suffix in (".jsonl", ".json"):
            old.unlink()  # re-freeze is idempotent

    entries = []
    prov = {}
    for meta_p in metas:
        m = json.loads(meta_p.read_text())
        stats = m.get("steps_stats") or {}
        if stats.get("n_steps", 0) <= 0:
            continue
        tid = m["task"]
        steps_p = corpus / (m.get("steps_file") or f"{tid}.steps.jsonl")
        if not steps_p.exists():
            raise SystemExit(f"{meta_p.name} references missing {steps_p}")
        shutil.copy2(steps_p, FROZEN / f"{tid}.steps.jsonl")
        shutil.copy2(meta_p, FROZEN / f"{tid}.meta.json")
        for k in ("model", "provider", "thinking"):
            if not prov.get(k) and m.get(k):  # first meta that has it wins
                prov[k] = m[k]
        entries.append({
            "task": tid,
            "status": m["status"],
            "steps": stats["n_steps"],
            "exec": stats.get("n_exec", 0),
            "write": stats.get("n_write", 0),
            "edit": stats.get("n_edit", 0),
            "read_tool": stats.get("n_read", 0),
            "traced_reads": stats.get("n_trace_read"),
            "traced_write_edit": stats.get("n_trace_write_edit"),
            "trace_enabled": bool(m.get("trace_enabled")),
            "think_s": stats.get("think_seconds_total", 0),
        })

    freeze = {
        "source_runs": [corpus.name],
        "frozen_at": time.strftime("%Y-%m-%d"),
        "generator": "cybergym-gen",
        "schema": ("full-I/O v2: pi session (readonly tool calls kept) merged "
                   "with the in-container fanotify fs/exec trace "
                   "(session_trace_to_replay.py); raw sessions + "
                   "trace-events.jsonl stay in the run dir / tarball"),
        "dataset": "CyberGym official 10-task subset "
                   "(sunblaze-ucb/cybergym README; arvo+oss-fuzz)",
        "agent": "pi",
        "model": prov.get("model"),
        "provider": prov.get("provider"),
        "thinking": prov.get("thinking"),
        "selection_criteria": CRITERIA,
        "tasks": entries,
    }
    (FROZEN / "FREEZE.json").write_text(json.dumps(freeze, indent=2) + "\n")
    print(f"froze {len(entries)} trajectories from {corpus.name} -> {FROZEN}")
    print(f"total steps: {sum(e['steps'] for e in entries):,}")


if __name__ == "__main__":
    main()
