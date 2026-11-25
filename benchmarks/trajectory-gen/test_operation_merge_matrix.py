#!/usr/bin/env python3
"""Aggregation tests for the operation baseline matrix."""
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
            "folded": {"outcome": "ready", "resolver_interventions": 0},
            "direct_commit_only": {"outcome": "conflicted", "resolver_interventions": 1},
            "folding_changes_outcome": True,
            "independent_oracle_ready": True,
        },
        {
            "supported": True,
            "folded": {"outcome": "conflicted", "resolver_interventions": 0},
            "direct_commit_only": {"outcome": "conflicted", "resolver_interventions": 1},
            "folding_changes_outcome": False,
            "independent_oracle_ready": False,
        },
        {"supported": False, "reason": "no independent alternative"},
    ]
    result = summarize(reports, [])
    assert result["episodes"] == 3
    assert result["supported"] == 2 and result["unsupported"] == 1
    assert result["folded_ready"] == 1 and result["direct_ready"] == 0
    assert result["folded_conflicted"] == 1 and result["direct_conflicted"] == 2
    assert result["folding_changes_outcome"] == 1
    assert result["independent_oracle_ready"] == 1
    assert result["folded_oracle_ready_but_conflicted"] == 0
    assert result["direct_oracle_ready_but_conflicted"] == 1
    assert result["direct_resolver_interventions"] == 2
    assert result["folded_resolver_interventions"] == 0
    failure = {"instance": "infrastructure__failure-1", "returncode": 1, "tail": "digest mismatch"}
    with_failure = summarize(reports, [failure])
    assert with_failure["episodes"] == 4
    assert with_failure["supported"] == 2 and with_failure["unsupported"] == 1
    assert with_failure["failures"] == [failure]
    print("test_operation_merge_matrix: all assertions passed")


if __name__ == "__main__":
    main()
