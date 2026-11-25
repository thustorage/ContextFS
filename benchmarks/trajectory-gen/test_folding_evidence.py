#!/usr/bin/env python3
"""Tests for multi-commit folding candidate measurements."""
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from folding_evidence import analyze_chains  # noqa: E402


def main():
    annotated = [
        {"kind": "edit", "path": "/testbed/src/x.py", "orig": 1, "turn": 1,
         "tool_call": "call-1", "edits": []},
        {"kind": "write", "path": "/testbed/src/x.py", "orig": 2, "turn": 2,
         "tool_call": "call-2", "content": "x"},
        {"kind": "write", "path": "/testbed/src/x.py", "orig": 3, "turn": 2,
         "tool_call": "call-2", "content": "y", "source": "trace"},
        {"kind": "edit", "path": "/testbed/src/y.py", "orig": 4, "turn": 2,
         "tool_call": "call-3", "edits": []},
    ]
    metrics = [
        {"turn": 1, "tool_call": "call-1", "commit": "c1",
         "operation_capture": {"status": "captured", "operations": 2, "replacement_bytes": 10}},
        {"turn": 1, "tool_call": "call-2", "commit": "c2"},
        {"turn": 2, "tool_call": "call-3", "commit": "c2"},
        {"turn": 2, "tool_call": "call-3", "commit": "c3"},
    ]
    result = analyze_chains(annotated, metrics)
    assert result["paths_with_multiple_session_effects"] == 1
    assert result["session_effects_in_multi_effect_paths"] == 2
    assert result["max_session_effects_per_path"] == 2
    assert result["multi_head_turns"] == 2
    assert result["multi_head_tool_calls"] == 1
    assert result["chains"][0]["origs"] == [1, 2]
    assert result["operation_capture"]["operations"] == 2
    assert result["operation_capture"]["captured_commits"] == 1
    assert result["operation_capture"]["replacement_bytes"] == 10
    assert result["operation_capture"]["fallbacks"] == []
    print("test_folding_evidence: all assertions passed")


if __name__ == "__main__":
    main()
