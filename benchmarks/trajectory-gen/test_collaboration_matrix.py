#!/usr/bin/env python3
"""Aggregation tests for the frozen Gate40 matrix."""
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from collaboration_matrix import DEFAULT_INSTANCES, summarize_reports  # noqa: E402


def report(instance, model, steps, commits, resolved):
    return {
        "instance": instance,
        "model": model,
        "frozen_steps": steps,
        "replay": {
            "expected_steps": steps,
            "executed_steps": steps,
            "generation_rc_pairs": commits,
            "generation_rc_mismatches": 0,
            "commits": commits,
            "distinct_commit_heads": commits - 1,
            "commit_latency_ms_total": commits * 2.5,
            "verified_paths": steps * 3,
            "fresh_materialization_verified": True,
        },
        "collaboration": {
            "source_heads": {"a": "a", "b": "b", "c": "c"},
            "automatic_integrated_sources": 2,
            "conflicts": 1,
            "resolver_interventions": 1,
            "resolved_bytes": resolved,
            "final_content_verified": True,
            "ancestry_verified": True,
        },
    }


def main():
    assert DEFAULT_INSTANCES == (
        "django__django-14404",
        "django__django-14855",
        "astropy__astropy-14096",
        "matplotlib__matplotlib-13989",
    )
    reports = [
        report("a", "deepseek-flash", 10, 2, 100),
        report("b", "qwen3.8-max", 20, 4, 200),
    ]
    result = summarize_reports(reports, [])
    assert result["episodes"] == 2 and result["passed"] == 2 and result["failed"] == 0
    assert result["models"] == {"deepseek-flash": 1, "qwen3.8-max": 1}
    assert result["replay"]["executed_steps"] == 30
    assert result["replay"]["commits"] == 6
    assert result["replay"]["distinct_commit_heads"] == 4
    assert result["replay"]["fresh_materialization_verified_paths"] == 90
    assert result["collaboration"]["automatic_integrated_sources"] == 4
    assert result["collaboration"]["resolved_bytes"] == 300
    failed = summarize_reports(reports[:1], [{"instance": "b", "returncode": 1}])
    assert failed["episodes"] == 2 and failed["passed"] == 1 and failed["failed"] == 1
    print("test_collaboration_matrix: all assertions passed")


if __name__ == "__main__":
    main()
