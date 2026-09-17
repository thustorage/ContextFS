#!/usr/bin/env python3
"""Freeze harvested terminal-bench trajectories into frozen/ (the replay artifact set).

NOTE: frozen/*.steps.jsonl are gitignored (data artifacts). Only FREEZE.json
and the small <task>.meta.json files are tracked. Distribute the trajectories
as a tarball, e.g.:
  tar czf /mnt/disk1/benchmarks/terminal-bench-trajectories-frozen-$(date +%F).tar.gz \
      -C benchmarks/terminal-bench-gen frozen

Mirrors benchmarks/osworld-gen/freeze.py conventions: copies
<task>.steps.jsonl + <task>.meta.json from the harvested corpus and writes
FREEZE.json with provenance, selection criteria, and per-task stats.

Run: python3 benchmarks/terminal-bench-gen/freeze.py [--corpus /mnt/disk/tmp/tbgen/corpus]
"""
import argparse
import json
import shutil
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
FROZEN = HERE / "frozen"

CRITERIA_V1 = [
    "all harvested trajectories with steps>0 frozen (no curation; first corpus)",
    "50/52 trials yielded steps; vllm-deepseek-streaming + vpp-loss-divergence "
    "lost to EnvironmentStartTimeoutError (image pull exceeded env-start timeout)",
    "agent runs capped at 0.1x task timeout (~48 min) — 26 trials end at "
    "AgentTimeoutError with salvaged sessions; trajectories are workload "
    "replays, not resolution attempts",
    "task resolution NOT graded (recorded as reward_reference metadata only)",
    "excluded from generation: 3 H100 GPU tasks (no local GPU) and 11 "
    "docker-compose tasks (incompatible with the required host-network "
    "overlay — this host has no docker bridge egress)",
]

CRITERIA_V2 = [
    "v2 recollection (2026-09-17): full-I/O trajectories — readonly tool calls "
    "kept (no longer dropped) + in-container fanotify fs/exec trace merged "
    "(trace_watcher sidecar; trace events carry source=trace; read steps are "
    "record-only at replay by default)",
    "50/50 tasks yielded steps (4 re-run after infra fixes: apt mirror repoint "
    "to mirrors.ustc.edu.cn over http — deb.debian.org unreachable since "
    "2026-09-17, agent-setup timeout x4 for ks-solver-cpp, /opt/py312 layer "
    "for the 2 no-python3 images)",
    "trace covers all 50; production-planning's trace had 1.04M "
    "verifier-phase events cut at the session end (watcher used to trace "
    "verifier containers sharing the trial mount — fixed to skip them)",
    "agent runs capped at 0.1x task timeout (~48 min) — 19 trials end at "
    "AgentTimeoutError with salvaged sessions; workload replays, not "
    "resolution attempts; reward as metadata only",
    "dataset resolved from the local clone benchmarks/terminal-bench/tasks "
    "(harbor registry DNS-blocked on this host since 2026-09-17)",
]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpus", type=Path, default=Path("/mnt/disk/tmp/tbgen/corpus"),
                    help="harvest.py output dir with <task>.steps.jsonl + .meta.json")
    ap.add_argument("--jobs", default="tb40-full",
                    help="comma-separated source job names (provenance)")
    ap.add_argument("--v2", action="store_true",
                    help="v2 corpus: full-I/O criteria + trace stats")
    args = ap.parse_args()

    metas = sorted(args.corpus.glob("*.meta.json"))
    if not metas:
        raise SystemExit(f"no meta files in {args.corpus} — run harvest.py first")

    FROZEN.mkdir(exist_ok=True)
    for old in FROZEN.glob("*"):
        if old.suffix in (".jsonl", ".json"):
            old.unlink()  # re-freeze is idempotent

    entries = []
    for meta_p in metas:
        m = json.loads(meta_p.read_text())
        stats = m.get("steps_stats") or {}
        if stats.get("n_steps", 0) <= 0:
            continue
        tid = m["instance_id"]
        steps_p = args.corpus / m["steps_file"]
        shutil.copy2(steps_p, FROZEN / f"{tid}.steps.jsonl")
        shutil.copy2(meta_p, FROZEN / f"{tid}.meta.json")
        entries.append({
            "task_id": tid,
            "source_trial": m["trial"],
            "status": m["status"],
            "reward_reference": m.get("reward"),
            "steps": stats["n_steps"],
            "exec": stats.get("n_exec", 0),
            "write": stats.get("n_write", 0),
            "edit": stats.get("n_edit", 0),
            "think_s": stats.get("think_seconds_total", 0),
            "cost_usd": m.get("cost_usd"),
            "trace_enabled": bool(m.get("trace_enabled")),
            "traced_reads": stats.get("n_trace_read", 0),
            "traced_write_edit": stats.get("n_trace_write_edit", 0),
        })

    freeze = {
        "source_jobs": args.jobs.split(","),
        "frozen_at": time.strftime("%Y-%m-%d"),
        "generator": "terminal-bench-gen",
        "dataset": "terminal-bench/terminal-bench@4.0.0",
        "agent": "pi (harbor installed agent, harbor 0.22.0)",
        "model": "deepseek-v4-flash",
        "thinking": "high",
        "agent_timeout_multiplier": 0.1,
        "selection_criteria": CRITERIA_V2 if args.v2 else CRITERIA_V1,
        "tasks": entries,
    }
    (FROZEN / "FREEZE.json").write_text(json.dumps(freeze, indent=2) + "\n")
    print(f"froze {len(entries)} trajectories -> {FROZEN}")
    print(f"total steps: {sum(e['steps'] for e in entries):,}")
    print(f"total cost: ${sum(e['cost_usd'] or 0 for e in entries):.2f}")


if __name__ == "__main__":
    main()
