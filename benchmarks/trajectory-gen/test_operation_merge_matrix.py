#!/usr/bin/env python3
"""Aggregation tests for the operation baseline matrix."""
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from operation_merge_matrix import summarize  # noqa: E402


def main():
    reports = [
        {
            "supported": True,
            "folded": {"outcome": "ready", "resolver_interventions": 0},
            "direct_commit_only": {"outcome": "conflicted", "resolver_interventions": 1},
            "folding_changes_outcome": True,
        },
        {
            "supported": True,
            "folded": {"outcome": "conflicted", "resolver_interventions": 0},
            "direct_commit_only": {"outcome": "conflicted", "resolver_interventions": 1},
            "folding_changes_outcome": False,
        },
        {"supported": False, "reason": "no independent alternative"},
    ]
    result = summarize(reports, [])
    assert result["episodes"] == 3
    assert result["supported"] == 2 and result["unsupported"] == 1
    assert result["folded_ready"] == 1 and result["direct_ready"] == 0
    assert result["folded_conflicted"] == 1 and result["direct_conflicted"] == 2
    assert result["folding_changes_outcome"] == 1
    assert result["direct_resolver_interventions"] == 2
    assert result["folded_resolver_interventions"] == 0
    print("test_operation_merge_matrix: all assertions passed")


if __name__ == "__main__":
    main()
