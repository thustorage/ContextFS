#!/usr/bin/env python3
"""Run the frozen representative real-LLM collaboration matrix."""
from __future__ import annotations

import argparse
import collections
import json
import os
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
DEFAULT_INSTANCES = (
    "django__django-14404",
    "django__django-14855",
    "astropy__astropy-14096",
    "matplotlib__matplotlib-13989",
)


def write_json(path, value):
    Path(path).write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")


def summarize_reports(reports, failures):
    summary = {
        "schema": "gate40-real-workload-matrix-v1",
        "episodes": len(reports) + len(failures),
        "passed": len(reports),
        "failed": len(failures),
        "models": dict(sorted(collections.Counter(
            report["model"] for report in reports
        ).items())),
        "replay": {
            "frozen_steps": sum(report["frozen_steps"] for report in reports),
            "expected_steps": sum(report["replay"]["expected_steps"] for report in reports),
            "executed_steps": sum(report["replay"]["executed_steps"] for report in reports),
            "generation_rc_pairs": sum(report["replay"]["generation_rc_pairs"] for report in reports),
            "generation_rc_mismatches": sum(report["replay"]["generation_rc_mismatches"] for report in reports),
            "commits": sum(report["replay"]["commits"] for report in reports),
            "operation_capture": {
                "captured_commits": sum(
                    report["replay"].get("operation_capture", {}).get("captured_commits", 0)
                    for report in reports
                ),
                "operations": sum(
                    report["replay"].get("operation_capture", {}).get("operations", 0)
                    for report in reports
                ),
                "replacement_bytes": sum(
                    report["replay"].get("operation_capture", {}).get("replacement_bytes", 0)
                    for report in reports
                ),
                "fallbacks": [
                    {"instance": report["instance"], **fallback}
                    for report in reports
                    for fallback in report["replay"].get("operation_capture", {}).get("fallbacks", [])
                ],
            },
            "distinct_commit_heads": sum(report["replay"]["distinct_commit_heads"] for report in reports),
            "commit_latency_ms_total": sum(report["replay"]["commit_latency_ms_total"] for report in reports),
            "fresh_materialization_verified_paths": sum(report["replay"]["verified_paths"] for report in reports),
            "all_fresh_materializations_verified": bool(reports) and all(
                report["replay"]["fresh_materialization_verified"] for report in reports
            ),
        },
        "collaboration": {
            "derived_sources": sum(
                len(report["collaboration"]["source_heads"]) for report in reports
            ),
            "automatic_integrated_sources": sum(
                report["collaboration"]["automatic_integrated_sources"] for report in reports
            ),
            "conflicts": sum(report["collaboration"]["conflicts"] for report in reports),
            "resolver_interventions": sum(
                report["collaboration"]["resolver_interventions"] for report in reports
            ),
            "resolved_bytes": sum(
                report["collaboration"]["resolved_bytes"] for report in reports
            ),
            "all_final_content_verified": bool(reports) and all(
                report["collaboration"]["final_content_verified"] for report in reports
            ),
            "all_ancestry_verified": bool(reports) and all(
                report["collaboration"]["ancestry_verified"] for report in reports
            ),
        },
        "failures": failures,
        "scope": "four frozen real-LLM single-agent episodes with derived A/B/C topology; no live model or natural multi-agent claim",
    }
    return summary


def run_matrix(args):
    out_dir = Path(args.out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    reports = []
    failures = []
    started = time.monotonic()
    for instance in args.instances:
        log = out_dir / f"{instance}.log"
        command = [
            sys.executable,
            str(HERE / "collaboration_replay.py"),
            "--instance", instance,
            "--frozen", args.frozen,
            "--generation", args.generation,
            "--out-dir", str(out_dir),
            "--repo-bin", args.repo_bin,
        ]
        if args.skip_full_replay:
            command.append("--skip-full-replay")
        with log.open("wb") as handle:
            completed = subprocess.run(
                command,
                cwd=REPO,
                env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
                stdout=handle,
                stderr=subprocess.STDOUT,
                check=False,
            )
        if completed.returncode != 0:
            tail = log.read_text(errors="replace")[-4000:]
            failures.append({"instance": instance, "returncode": completed.returncode, "log": str(log), "tail": tail})
            print(f"GATE40_EPISODE_FAIL {instance} rc={completed.returncode} log={log}", flush=True)
            continue
        latest = json.loads((out_dir / "latest-run.json").read_text())
        report = json.loads(Path(latest["report"]).read_text())
        if report["instance"] != instance:
            raise RuntimeError(f"report pointer selected {report['instance']} instead of {instance}")
        reports.append(report)
        print(
            f"GATE40_EPISODE_PASS {instance} "
            f"steps={report['replay']['executed_steps']}/{report['replay']['expected_steps']} "
            f"commits={report['replay']['commits']} "
            f"heads={report['replay']['distinct_commit_heads']} "
            f"conflicts={report['collaboration']['conflicts']}",
            flush=True,
        )
    summary = summarize_reports(reports, failures)
    summary["wall_seconds"] = time.monotonic() - started
    summary["episodes_detail"] = [
        {
            "instance": report["instance"],
            "model": report["model"],
            "session_id": report["session_id"],
            "frozen_steps": report["frozen_steps"],
            "replay": report["replay"],
            "collaboration": report["collaboration"],
            "seeded_head": report["seeded_head"],
            "seeded_setup_commits": report["seeded_setup_commits"],
            "image_digests": report["image_digests"],
        }
        for report in reports
    ]
    write_json(out_dir / "matrix-report.json", summary)
    write_json(out_dir / "latest-matrix.json", {"report": str(out_dir / "matrix-report.json")})
    print(json.dumps({"gate40_matrix": "PASS" if not failures else "FAIL", "summary": summary}, indent=2, sort_keys=True))
    if failures:
        raise SystemExit(1)
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--instances", nargs="+", default=list(DEFAULT_INSTANCES))
    parser.add_argument("--frozen", default=str(HERE / "frozen500"))
    parser.add_argument("--generation", default=str(HERE / "out/qwen500-full-io"))
    parser.add_argument("--out-dir", default=str(REPO / "out/gate40-real-workload-matrix"))
    parser.add_argument("--repo-bin", default=os.environ.get("AGENTVFS_REPO_BIN", str(REPO / "target/debug/agentvfs-repo")))
    parser.add_argument("--skip-full-replay", action="store_true")
    args = parser.parse_args()
    run_matrix(args)


if __name__ == "__main__":
    main()
