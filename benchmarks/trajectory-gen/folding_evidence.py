#!/usr/bin/env python3
"""Measure multi-commit folding candidates from persisted Gate40 replay runs."""
from __future__ import annotations

import argparse
import collections
import json
from pathlib import Path

HERE = Path(__file__).resolve().parent
from collaboration_replay import effect_steps, load_jsonl, operation_capture_summary


def analyze_chains(annotated, replay_metrics):
    by_path = collections.defaultdict(list)
    for step in effect_steps(annotated):
        if step.get("source") == "trace":
            continue
        by_path[step["path"]].append(step)
    chains = []
    for path, steps in sorted(by_path.items()):
        if len(steps) < 2:
            continue
        chains.append({
            "path": path,
            "effects": len(steps),
            "origs": [step["orig"] for step in steps],
            "turns": sorted({step["turn"] for step in steps}),
            "tool_calls": sorted({step["tool_call"] for step in steps}),
            "kinds": [step["kind"] for step in steps],
        })
    heads_by_turn = collections.defaultdict(list)
    heads_by_tool = collections.defaultdict(list)
    for metric in replay_metrics:
        for mapping, key in ((heads_by_turn, metric["turn"]), (heads_by_tool, metric["tool_call"])):
            if metric["commit"] not in mapping[key]:
                mapping[key].append(metric["commit"])
    return {
        "paths_with_multiple_session_effects": len(chains),
        "session_effects_in_multi_effect_paths": sum(chain["effects"] for chain in chains),
        "max_session_effects_per_path": max((chain["effects"] for chain in chains), default=0),
        "multi_head_turns": sum(1 for heads in heads_by_turn.values() if len(heads) > 1),
        "multi_head_tool_calls": sum(1 for heads in heads_by_tool.values() if len(heads) > 1),
        "operation_capture": operation_capture_summary(replay_metrics),
        "chains": chains,
    }


def analyze_run(run_dir):
    run_dir = Path(run_dir)
    annotated = load_jsonl(run_dir / "annotated.jsonl")
    replay_metrics = json.loads((run_dir / "replay-commits.json").read_text())
    report = json.loads((run_dir / "gate39-report.json").read_text())
    return {
        "instance": report["instance"],
        "model": report["model"],
        "session_id": report["session_id"],
        **analyze_chains(annotated, replay_metrics),
    }


def find_latest_runs(matrix_dir, instances):
    matrix_dir = Path(matrix_dir)
    runs = []
    for instance in instances:
        candidates = sorted(
            (path for path in matrix_dir.glob(f"{instance}-*") if (path / "gate39-report.json").exists()),
            key=lambda path: path.stat().st_mtime,
        )
        if not candidates:
            raise FileNotFoundError(f"no completed Gate39 run for {instance} in {matrix_dir}")
        runs.append(candidates[-1])
    return runs


def summarize_runs(runs):
    details = [analyze_run(run_dir) for run_dir in runs]
    captured_operations = sum(
        detail["operation_capture"]["operations"] for detail in details
    )
    return {
        "schema": "gate41-folding-evidence-v1",
        "episodes": len(details),
        "paths_with_multiple_session_effects": sum(
            detail["paths_with_multiple_session_effects"] for detail in details
        ),
        "session_effects_in_multi_effect_paths": sum(
            detail["session_effects_in_multi_effect_paths"] for detail in details
        ),
        "max_session_effects_per_path": max(
            (detail["max_session_effects_per_path"] for detail in details), default=0
        ),
        "multi_head_turns": sum(detail["multi_head_turns"] for detail in details),
        "multi_head_tool_calls": sum(detail["multi_head_tool_calls"] for detail in details),
        "operation_capture": {
            "captured_commits": sum(
                detail["operation_capture"]["captured_commits"] for detail in details
            ),
            "operations": captured_operations,
            "replacement_bytes": sum(
                detail["operation_capture"]["replacement_bytes"] for detail in details
            ),
            "fallbacks": [
                {"instance": detail["instance"], **fallback}
                for detail in details
                for fallback in detail["operation_capture"]["fallbacks"]
            ],
        },
        "episodes_detail": details,
        "scope": "real Pi session edit chains and actual replay commit heads",
        "limitation": (
            "real Pi edits produce verified AVC3 operations; write/exec effects remain snapshots and folding gains require separate merge evaluation"
            if captured_operations
            else "no AVC3 edit_ops were captured; these are folding candidates, not measured operation compatibility or automatic-merge gains"
        ),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--matrix-dir", required=True)
    parser.add_argument("--instances", nargs="+", required=True)
    parser.add_argument("--out", help="output JSON path (defaults to <matrix-dir>/folding-evidence.json)")
    args = parser.parse_args()
    result = summarize_runs(find_latest_runs(args.matrix_dir, args.instances))
    output = Path(args.out) if args.out else Path(args.matrix_dir) / "folding-evidence.json"
    output.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n")
    print(json.dumps(result, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
