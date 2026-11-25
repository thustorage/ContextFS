#!/usr/bin/env python3
"""Run fixed independent operation-folding baseline cases."""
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
        "schema": "gate42-operation-merge-matrix-v1",
        "episodes": len(reports) + len(failures),
        "supported": len(supported),
        "unsupported": len(reports) - len(supported),
        "folded_ready": sum(report["folded"]["outcome"] == "ready" for report in supported),
        "direct_ready": sum(report["direct_commit_only"]["outcome"] == "ready" for report in supported),
        "folded_conflicted": sum(report["folded"]["outcome"] != "ready" for report in supported),
        "direct_conflicted": sum(report["direct_commit_only"]["outcome"] != "ready" for report in supported),
        "folding_changes_outcome": sum(report["folding_changes_outcome"] for report in supported),
        "independent_oracle_ready": sum(report["independent_oracle_ready"] for report in supported),
        "folded_oracle_ready_but_conflicted": sum(
            report["independent_oracle_ready"] and report["folded"]["outcome"] != "ready"
            for report in supported
        ),
        "direct_oracle_ready_but_conflicted": sum(
            report["independent_oracle_ready"] and report["direct_commit_only"]["outcome"] != "ready"
            for report in supported
        ),
        "folded_resolver_interventions": sum(report["folded"]["resolver_interventions"] for report in supported),
        "direct_resolver_interventions": sum(report["direct_commit_only"]["resolver_interventions"] for report in supported),
        "reports": reports,
        "failures": failures,
        "scope": "fixed real alternative-operation cases with folded/direct-only histories; unsupported cases retained",
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out-dir", default=str(REPO / "out/gate42-operation-merge-evaluation"))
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
            print(f"GATE42_CASE_FAIL {instance} rc={completed.returncode}", flush=True)
            continue
        latest = json.loads((case_out / "latest-evaluation.json").read_text())
        report = json.loads(Path(latest["report"]).read_text())
        if not report.get("supported", True):
            print(f"GATE42_CASE_UNSUPPORTED {instance}: {report['reason']}", flush=True)
        else:
            print(
                f"GATE42_CASE_RESULT {instance} folded={report['folded']['outcome']} "
                f"direct={report['direct_commit_only']['outcome']} "
                f"changes={report['folding_changes_outcome']}",
                flush=True,
            )
        reports.append(report)
    summary = summarize(reports, failures)
    (out_dir / "matrix-report.json").write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n")
    (out_dir / "latest-matrix.json").write_text(json.dumps({"report": str(out_dir / "matrix-report.json")}, indent=2) + "\n")
    print(json.dumps({"gate42_matrix": "FAIL" if failures else "PASS", "summary": summary}, indent=2, sort_keys=True))
    if failures:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
