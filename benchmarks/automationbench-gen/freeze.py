#!/usr/bin/env python3
"""Freeze generated AutomationBench trajectories into frozen/ (the replay
artifact set).

NOTE: frozen/*.steps.jsonl are gitignored (data artifacts). Only FREEZE.json
and the small <task>.meta.json files are tracked. Distribute the trajectories
as a tarball, e.g.:
  tar czf /mnt/disk1/benchmarks/automationbench-trajectories-frozen-$(date +%F).tar.gz \
      -C benchmarks/automationbench-gen frozen

Mirrors benchmarks/toolathlon-gen/freeze.py conventions: copies
<task>.steps.jsonl + <task>.meta.json from the generation corpus and writes
FREEZE.json with provenance, selection criteria, and per-task stats.

Run: python3 benchmarks/automationbench-gen/freeze.py [--corpus out/<run_id>]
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
    "stratified 30-task sample: 5 per scored public domain (sales/"
    "marketing/operations/support/finance/hr), smallest post-noise "
    "initial_states with distinct service sets first (modest step counts)",
    "all generated trajectories with tool calls>0 frozen (no curation)",
    "trajectories are workload replays; the trailing __ab_eval__ step "
    "records the end-state rubric (deterministic replay reproduces the "
    "generation-time score — asserted by replay_check.py)",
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
        if stats.get("n_toolcall", 0) <= 0:
            continue
        tid = m["task"]
        steps_p = corpus / (m.get("steps_file") or f"{tid}.steps.jsonl")
        if not steps_p.exists():
            raise SystemExit(f"{meta_p.name} references missing {steps_p}")
        shutil.copy2(steps_p, FROZEN / f"{tid}.steps.jsonl")
        shutil.copy2(meta_p, FROZEN / f"{tid}.meta.json")
        for k in ("model", "provider", "reasoning_effort", "toolset"):
            if not prov.get(k) and m.get(k):  # first meta that has it wins
                prov[k] = m[k]
        entries.append({
            "task": tid,
            "status": m["status"],
            "steps": stats["n_steps"],
            "toolcall": stats.get("n_toolcall", 0),
            "bad_argument_calls": stats.get("bad_argument_calls", 0),
            "id_coupled": stats.get("id_coupled_steps", 0),
            "obs_gaps": stats.get("observation_gaps", 0),
            "think_s": stats.get("think_seconds_total", 0),
            "gen_score": m.get("gen_score"),
            "gen_passed": m.get("gen_passed"),
        })

    freeze = {
        "source_runs": [corpus.name],
        "frozen_at": time.strftime("%Y-%m-%d"),
        "generator": "automationbench-gen",
        "schema": ("full-I/O v2: every recorded tool call kept (including "
                   "_bad_arguments calls, replay-skipped) with its "
                   "observation; trailing __ab_eval__ rubric step; raw "
                   "export.json stays in the run dir / tarball"),
        "dataset": ("zapier/AutomationBench public domains "
                    "(30 stratified tasks; clone at benchmarks/"
                    "AutomationBench, defs frozen under tasks/)"),
        "model": prov.get("model"),
        "provider": prov.get("provider"),
        "reasoning_effort": prov.get("reasoning_effort"),
        "toolset": prov.get("toolset"),
        "selection_criteria": CRITERIA,
        "tasks": entries,
    }
    (FROZEN / "FREEZE.json").write_text(json.dumps(freeze, indent=2) + "\n")
    print(f"froze {len(entries)} trajectories from {corpus.name} -> {FROZEN}")
    print(f"total steps: {sum(e['steps'] for e in entries):,}")
    print(f"gen scores: {sum(1 for e in entries if e['gen_passed'])}/"
          f"{len(entries)} passed at generation")


if __name__ == "__main__":
    main()
