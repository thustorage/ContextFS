#!/usr/bin/env python3
"""Tests for independent folded/direct-only operation evaluation."""
import os
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))

from collaboration_replay import Authority, pi_edit_operations  # noqa: E402
from operation_merge_eval import (  # noqa: E402
    Alternative,
    NoAlternativeError,
    change_analysis,
    find_alternative,
    merge_byte_changes,
    run_evaluation,
)


def operation(data, path, start, end, replacement):
    return {
        "path_hex": path.encode().hex(),
        "start": start,
        "end": end,
        "replacement_hex": replacement.encode().hex(),
    }


def alternative_fixture():
    path = "/testbed/f"
    base = b"a\nb\nc\nd\ne\nf\ng\nh\n"
    pivot_step = {
        "path": path,
        "turn": 1,
        "tool_call": "pivot",
        "edits": [{"oldText": "b\n", "newText": "B\n"}],
    }
    pivot = b"a\nB\nc\nd\ne\nf\ng\nh\n"
    left_step = {
        "path": path,
        "turn": 2,
        "tool_call": "left",
        "edits": [{"oldText": "f\n", "newText": "T\n"}],
    }
    right_step = {
        "path": path,
        "turn": 3,
        "tool_call": "right",
        "edits": [{"oldText": "g\n", "newText": "Z\n"}],
    }
    left = b"a\nB\nc\nd\ne\nT\ng\nh\n"
    right = b"a\nB\nc\nd\ne\nf\nZ\nh\n"
    pivot_ops, _ = pi_edit_operations(base, pivot, pivot_step)
    left_ops, _ = pi_edit_operations(pivot, left, left_step)
    right_ops, _ = pi_edit_operations(pivot, right, right_step)
    return Alternative(
        path, base, pivot, left, right,
        [(pivot_step, pivot_ops)], left_step, right_step, left_ops, right_ops,
    )


def selection_test():
    edits = [
        {"path": "/testbed/f", "turn": 1, "tool_call": "pivot",
         "edits": [{"oldText": "ab", "newText": "XXab"}]},
        {"path": "/testbed/f", "turn": 2, "tool_call": "left",
         "edits": [{"oldText": "f", "newText": "T"}]},
        {"path": "/testbed/f", "turn": 3, "tool_call": "right",
         "edits": [{"oldText": "g", "newText": "Z"}]},
    ]
    alternative = find_alternative(b"abcdefgh", edits)
    assert alternative.pivot == b"XXabcdefgh"
    assert alternative.left == b"XXabcdeTgh"
    assert alternative.right == b"XXabcdefZh"
    assert len(alternative.pivot_chain) == 1
    try:
        find_alternative(b"abcdefgh", edits[:1])
    except NoAlternativeError:
        pass
    else:
        raise AssertionError("single-edit input must be unsupported")


def insertion_conflict_test():
    assert merge_byte_changes(b"abcdef", [
        (1, 1, b"LEFT", 0), (5, 5, b"RIGHT", 1),
    ]) == b"aLEFTbcdeRIGHTf"
    assert merge_byte_changes(b"abcdef", [
        (1, 1, b"LEFT", 0), (1, 1, b"RIGHT", 1),
    ]) is None
    disjoint = change_analysis(b"abcdef", b"aLEFTbcdef", b"abcdeRIGHTf")
    assert disjoint["conflicting_ranges"] == []
    assert disjoint["left"] == [{"start": 1, "end": 1, "replacement_bytes": 4}]
    assert disjoint["right"] == [{"start": 5, "end": 5, "replacement_bytes": 5}]
    same_point = change_analysis(b"abcdef", b"aLEFTbcdef", b"aRIGHTbcdef")
    assert same_point["conflicting_ranges"] == [
        {"left": {"start": 1, "end": 1}, "right": {"start": 1, "end": 1}}
    ]
    identical = change_analysis(b"abcdef", b"aLEFTbcdef", b"aLEFTbcdef")
    assert identical["conflicting_ranges"] == []


def authority_test(tmp):
    repo_bin = os.environ.get("AGENTVFS_REPO_BIN", str(REPO / "target/debug/agentvfs-repo"))
    if not Path(repo_bin).exists():
        print("test_operation_merge_eval: authority test skipped (no binary)")
        return
    authority = Authority(tmp / "authority", repo_bin)
    try:
        client = authority.start()
        alternative = alternative_fixture()
        report = run_evaluation(
            authority, client, {"instance": "test__folding-1", "model": "test-model", "session_id": "test-session"},
            alternative, tmp,
        )
        assert report["folded"]["outcome"] == "ready"
        assert report["folded"]["content_verified"] and report["folded"]["ancestry_verified"]
        assert report["direct_commit_only"]["outcome"] == "ready"
        assert report["direct_commit_only"]["content_verified"]
        assert report["direct_commit_only"]["ancestry_verified"]
        assert report["independent_oracle_ready"]
        assert report["independent_byte_ranges"]["conflicting_ranges"] == []
        assert report["live_llm_calls"] == 0
        assert not report["natural_multi_agent_trace"]
    finally:
        authority.stop()


def main():
    selection_test()
    insertion_conflict_test()
    with tempfile.TemporaryDirectory(prefix="agentvfs-g42-eval-") as directory:
        authority_test(Path(directory))
    print("test_operation_merge_eval: all assertions passed")


if __name__ == "__main__":
    main()
