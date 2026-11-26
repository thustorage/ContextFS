#!/usr/bin/env python3
"""Aggregation tests for the shared-pivot merge matrix."""
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from operation_merge_matrix import DEFAULT_CASES, summarize  # noqa: E402


def main():
    assert DEFAULT_CASES[:2] == (
        ("scikit-learn__scikit-learn-11310", "/testbed/sklearn/model_selection/_search.py"),
        ("sympy__sympy-21847", "/testbed/sympy/polys/tests/test_monomials.py"),
    )
    assert {instance for instance, _ in DEFAULT_CASES} == {
        "scikit-learn__scikit-learn-11310",
        "sympy__sympy-21847",
        "sympy__sympy-19954",
        "sympy__sympy-13480",
        "django__django-16667",
        "matplotlib__matplotlib-26113",
    }
    reports = [
        {
            "supported": True,
            "shared_merge_base_verified": True,
            "same_final_trees_verified": True,
            "operations": {"outcome": "ready", "resolver_interventions": 0, "oracle_ready": True},
            "snapshot_only": {"outcome": "conflicted", "resolver_interventions": 1, "oracle_ready": True},
            "operations_changes_outcome": True,
        },
        {
            "supported": True,
            "shared_merge_base_verified": True,
            "same_final_trees_verified": True,
            "operations": {"outcome": "conflicted", "resolver_interventions": 1, "oracle_ready": False},
            "snapshot_only": {"outcome": "conflicted", "resolver_interventions": 1, "oracle_ready": False},
            "operations_changes_outcome": False,
        },
        {"supported": False, "reason": "no independent alternative"},
    ]
    result = summarize(reports, [])
    assert result["episodes"] == 3
    assert result["supported"] == 2 and result["unsupported"] == 1
    assert result["shared_merge_base_verified"] == 2
    assert result["same_final_trees_verified"] == 2
    assert result["operations_ready"] == 1 and result["snapshot_ready"] == 0
    assert result["operations_conflicted"] == 1 and result["snapshot_conflicted"] == 2
    assert result["operations_changes_outcome"] == 1
    assert result["operations_oracle_ready"] == 1
    assert result["snapshot_oracle_ready"] == 1
    assert result["operations_oracle_ready_but_conflicted"] == 0
    assert result["snapshot_oracle_ready_but_conflicted"] == 1
    assert result["operations_resolver_interventions"] == 1
    assert result["snapshot_resolver_interventions"] == 2
    assert not result["multi_commit_folding_evaluated"]
    failure = {"instance": "infrastructure__failure-1", "returncode": 1, "tail": "digest mismatch"}
    with_failure = summarize(reports, [failure])
    assert with_failure["episodes"] == 4
    assert with_failure["supported"] == 2 and with_failure["unsupported"] == 1
    assert with_failure["failures"] == [failure]
    print("test_operation_merge_matrix: all assertions passed")


if __name__ == "__main__":
    main()
