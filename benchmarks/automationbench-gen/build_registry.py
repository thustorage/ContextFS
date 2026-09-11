#!/usr/bin/env python3
"""Build the AutomationBench task registry + frozen task-def JSONs.

One-time, offline (no LLM): samples the stratified task set from the
AutomationBench dataset (clone at benchmarks/AutomationBench — needs its uv
venv; see README) and writes:

  tasks/<task_id>.json          the task def the replay fixture ships:
                                 {example_id, task_name, prompt, info:
                                  {zapier_tools, initial_state, assertions}}
                                 — initial_state is the POST-noise world
                                 (domains/*/_noise.py runs at dataset build,
                                 seeded), so replay needs no dataset code.
  automationbench-tasks.json    registry mirroring toolathlon-tasks.json's
                                 schema ({schema, image, image_digest,
                                 workspace, user, env, tasks}), one entry
                                 per sampled task with replay_class/steps
                                 (steps filled from frozen/ when present).

Selection (30 tasks = 5 per scored domain, the 6 public domains — the
200-task `simple` set is excluded like upstream's scored runs): within a
domain, tasks sorted by initial_state size (a modest-step-count proxy —
smaller worlds ⇒ shorter lookups) and picked for distinct service sets
first (workload coverage across the SaaS surface), smallest filling the
rest.

Run:  uv run --project benchmarks/AutomationBench \
          python benchmarks/automationbench-gen/build_registry.py
  (or any python with automationbench importable)
"""
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
TASKS_OUT = HERE / "tasks"
REGISTRY = HERE / "automationbench-tasks.json"
PER_DOMAIN = 5
SCHEMA = "automationbench-tasks/v1"
# filled by docker build -f Dockerfile.agentstate (local image id; no hub
# digest — same convention as toolathlon-tasks.json)
IMAGE = "automationbench-agentstate:20260910"

try:
    from automationbench.domains import PUBLIC_DOMAINS, get_domain_dataset
except ImportError:
    sys.exit("automationbench not importable — run via the clone's venv "
             "(uv sync in benchmarks/AutomationBench, or see README.md)")


def select_domain(ds, n=PER_DOMAIN):
    rows = []
    for r in ds:
        info = r["info"]
        if isinstance(info, str):
            info = json.loads(info)
        rows.append({
            "example_id": r["example_id"],
            "task_name": info["task_name"],
            "prompt": r["prompt"],
            "info": info,
            "services": sorted(k for k in info["initial_state"]
                               if k != "meta"),
            "state_bytes": len(json.dumps(info["initial_state"])),
        })
    rows.sort(key=lambda x: x["state_bytes"])
    chosen, seen = [], set()
    for row in rows:  # pass 1: distinct service sets (coverage)
        key = tuple(row["services"])
        if len(chosen) < n and key not in seen:
            chosen.append(row)
            seen.add(key)
    for row in rows:  # pass 2: smallest remainder
        if len(chosen) >= n:
            break
        if row not in chosen:
            chosen.append(row)
    return chosen


def main():
    TASKS_OUT.mkdir(exist_ok=True)
    for old in TASKS_OUT.glob("*.json"):
        old.unlink()  # rebuild is idempotent
    tasks = {}
    for domain in PUBLIC_DOMAINS:
        for row in select_domain(get_domain_dataset(domain)):
            tid = row["task_name"]
            (TASKS_OUT / f"{tid}.json").write_text(json.dumps(
                {"example_id": row["example_id"],
                 "task_name": tid,
                 "prompt": row["prompt"],
                 "info": {"zapier_tools": row["info"]["zapier_tools"],
                          "initial_state": row["info"]["initial_state"],
                          "assertions": row["info"].get("assertions", [])}},
                indent=1) + "\n")
            frozen = HERE / "frozen" / f"{tid}.steps.jsonl"
            tasks[tid] = {
                "domain": domain,
                "replay_class": "clean",
                "services": row["services"],
                "zapier_tools": len(row["info"]["zapier_tools"]),
                "assertions": len(row["info"].get("assertions", [])),
                "state_bytes": row["state_bytes"],
                "notes": (f"post-noise world {row['state_bytes']}B over "
                          f"{','.join(row['services']) or 'no services'}; "
                          f"{len(row['info']['zapier_tools'])} granted tools"),
            }
            if frozen.exists():  # steps fill once generated
                tasks[tid]["steps"] = sum(
                    1 for l in frozen.read_text().splitlines() if l.strip())
    reg = {
        "schema": SCHEMA,
        "_comment": ("Registry of the 30 stratified AutomationBench tasks "
                     "(5 per scored public domain; the 200-task 'simple' "
                     "set excluded, as in upstream scored runs). Heap-state "
                     "family: per-task environment = ONE shared fixture "
                     "image + the task def at /opt/agentstate/ab-tasks/"
                     "<task>.json; the episode world lives only in the "
                     "ab_playback process heap. Steps counted from frozen/ "
                     "once generated."),
        "image": IMAGE,
        "image_digest": "sha256:7458d2f7abbf4b5fde58025d75f52a79f34ec033af1a3f68075d1180df4b7080",
        "_image_comment": ("Local build by benchmarks/automationbench-gen/"
                           "Dockerfile.agentstate (python:3.13-slim + uv + "
                           "uv sync --locked of the AutomationBench deps; "
                           "build with --network host — no bridge egress "
                           "here). Digest = the local image ID (no hub "
                           "digest — the toolathlon-tasks.json convention); "
                           "realign on rebuild."),
        "workspace": "/workspace",
        "user": "root",
        "env": {"AGENTSTATE_AB_PYTHON":
                "/opt/automationbench/.venv/bin/python"},
        "tasks": dict(sorted(tasks.items())),
    }
    REGISTRY.write_text(json.dumps(reg, indent=1) + "\n")
    print(f"{len(tasks)} tasks -> {TASKS_OUT} + {REGISTRY.name}")
    for tid, t in sorted(tasks.items()):
        print(f"  {tid:45s} {t['state_bytes']:6d}B "
              f"{t['zapier_tools']:2d}t {t['assertions']:2d}a")


if __name__ == "__main__":
    main()
