#!/usr/bin/env python3
"""Run fixed shared-pivot operation versus snapshot merge cases."""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
DEFAULT_CASES = (
    ("scikit-learn__scikit-learn-11310", "/testbed/sklearn/model_selection/_search.py"),
    ("sympy__sympy-21847", "/testbed/sympy/polys/tests/test_monomials.py"),
    ("sympy__sympy-19954", "/testbed/sympy/combinatorics/tests/test_perm_groups.py"),
    ("sympy__sympy-13480", "/testbed/sympy/functions/elementary/tests/test_hyperbolic.py"),
    ("django__django-16667", "/testbed/django/forms/widgets.py"),
    ("matplotlib__matplotlib-26113", "/testbed/lib/matplotlib/tests/test_axes.py"),
)


def summarize(reports, failures):
    supported = [report for report in reports if report.get("supported")]
    return {
        "schema": "gate43-shared-pivot-merge-matrix-v1",
        "episodes": len(reports) + len(failures),
        "supported": len(supported),
        "unsupported": len(reports) - len(supported),
        "shared_merge_base_verified": sum(report["shared_merge_base_verified"] for report in supported),
        "same_final_trees_verified": sum(report["same_final_trees_verified"] for report in supported),
        "operations_ready": sum(report["operations"]["outcome"] == "ready" for report in supported),
        "snapshot_ready": sum(report["snapshot_only"]["outcome"] == "ready" for report in supported),
        "operations_conflicted": sum(report["operations"]["outcome"] != "ready" for report in supported),
        "snapshot_conflicted": sum(report["snapshot_only"]["outcome"] != "ready" for report in supported),
        "operations_changes_outcome": sum(report["operations_changes_outcome"] for report in supported),
        "operations_oracle_ready": sum(report["operations"]["oracle_ready"] for report in supported),
        "snapshot_oracle_ready": sum(report["snapshot_only"]["oracle_ready"] for report in supported),
        "operations_oracle_ready_but_conflicted": sum(
            report["operations"]["oracle_ready"] and report["operations"]["outcome"] != "ready"
            for report in supported
        ),
        "snapshot_oracle_ready_but_conflicted": sum(
            report["snapshot_only"]["oracle_ready"] and report["snapshot_only"]["outcome"] != "ready"
            for report in supported
        ),
        "operations_resolver_interventions": sum(report["operations"]["resolver_interventions"] for report in supported),
        "snapshot_resolver_interventions": sum(report["snapshot_only"]["resolver_interventions"] for report in supported),
        "multi_commit_folding_evaluated": False,
        "reports": reports,
        "failures": failures,
        "scope": "fixed shared-pivot final-state three-way merges; operation and snapshot arms share merge bases and final trees; unsupported cases retained",
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out-dir", default=str(REPO / "out/gate43-shared-pivot-merge"))
    parser.add_argument("--repo-bin", default=os.environ.get("AGENTVFS_REPO_BIN", str(REPO / "target/debug/agentvfs-repo")))
    args = parser.parse_args()
    out_dir = Path(args.out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    reports = []
    failures = []
    for instance, path in DEFAULT_CASES:
        case_out = out_dir / instance
        case_out.mkdir(exist_ok=True)
        log = case_out / "evaluation.log"
        command = [
            sys.executable, str(HERE / "operation_merge_eval.py"),
            "--instance", instance, "--path", path,
            "--out-dir", str(case_out), "--repo-bin", args.repo_bin,
        ]
        with log.open("wb") as handle:
            completed = subprocess.run(command, cwd=REPO, stdout=handle, stderr=subprocess.STDOUT, check=False)
        if completed.returncode != 0:
            failures.append({
                "instance": instance,
                "returncode": completed.returncode,
                "tail": log.read_text(errors="replace")[-3000:],
            })
            print(f"GATE43_CASE_FAIL {instance} rc={completed.returncode}", flush=True)
            continue
        latest = json.loads((case_out / "latest-evaluation.json").read_text())
        report = json.loads(Path(latest["report"]).read_text())
        if not report.get("supported", True):
            print(f"GATE43_CASE_UNSUPPORTED {instance}: {report['reason']}", flush=True)
        else:
            print(
                f"GATE43_CASE_RESULT {instance} operations={report['operations']['outcome']} "
                f"snapshot={report['snapshot_only']['outcome']} "
                f"changes={report['operations_changes_outcome']}",
                flush=True,
            )
        reports.append(report)
    summary = summarize(reports, failures)
    (out_dir / "matrix-report.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
    (out_dir / "latest-matrix.json").write_text(json.dumps({"report": str(out_dir / "matrix-report.json")}, indent=2) + "\n")
    print(json.dumps({"gate43_matrix": "FAIL" if failures else "PASS", "summary": summary}, indent=2, sort_keys=True))
    if failures:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
