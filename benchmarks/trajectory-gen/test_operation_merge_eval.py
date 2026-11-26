#!/usr/bin/env python3
"""Tests for shared-pivot operation versus snapshot evaluation."""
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
    base = b"abcdefgh"
    pivot_step = {
        "path": path,
        "turn": 1,
        "tool_call": "pivot",
        "edits": [{"oldText": "h", "newText": "H"}],
    }
    pivot = b"abcdefgH"
    left_step = {
        "path": path,
        "turn": 2,
        "tool_call": "left",
        "edits": [{"oldText": "f", "newText": "T"}],
    }
    right_step = {
        "path": path,
        "turn": 3,
        "tool_call": "right",
        "edits": [{"oldText": "g", "newText": "Z"}],
    }
    left = b"abcdeTgH"
    right = b"abcdefZH"
    pivot_ops, _ = pi_edit_operations(base, pivot, pivot_step)
    left_ops, _ = pi_edit_operations(pivot, left, left_step)
    right_ops, _ = pi_edit_operations(pivot, right, right_step)
    return Alternative(
        path, base, pivot, left, right,
        [(pivot_step, pivot_ops)], left_step, right_step, left_ops, right_ops,
    )


def fallback_fixture():
    path = "/testbed/f"
    base = b"base\na\nb\nc\n"
    pivot_step = {
        "path": path, "turn": 1, "tool_call": "pivot",
        "edits": [{"oldText": "base\n", "newText": "pivot\n"}],
    }
    pivot = b"pivot\na\nb\nc\n"
    left_step = {
        "path": path, "turn": 2, "tool_call": "left",
        "edits": [{"oldText": "a\nb\nc\n", "newText": "A\nb\nc\n"}],
    }
    right_step = {
        "path": path, "turn": 3, "tool_call": "right",
        "edits": [{"oldText": "a\nb\nc\n", "newText": "a\nb\nC\n"}],
    }
    left = b"pivot\nA\nb\nc\n"
    right = b"pivot\na\nb\nC\n"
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
        assert report["shared_merge_base_verified"]
        assert report["same_final_trees_verified"]
        assert not report["multi_commit_folding_evaluated"]
        assert report["operations"]["outcome"] == "ready"
        assert report["operations"]["content_verified"] and report["operations"]["ancestry_verified"]
        assert report["operations"]["oracle_ready"]
        assert report["snapshot_only"]["outcome"] == "conflicted"
        assert report["snapshot_only"]["resolver_interventions"] == 1
        assert report["snapshot_only"]["content_verified"]
        assert report["snapshot_only"]["ancestry_verified"]
        assert report["operations_changes_outcome"]
        assert report["live_llm_calls"] == 0
        assert not report["natural_multi_agent_trace"]
    finally:
        authority.stop()


def authority_fallback_test(tmp):
    repo_bin = os.environ.get("AGENTVFS_REPO_BIN", str(REPO / "target/debug/agentvfs-repo"))
    if not Path(repo_bin).exists():
        return
    authority = Authority(tmp / "authority", repo_bin)
    try:
        client = authority.start()
        report = run_evaluation(
            authority, client,
            {"instance": "test__fallback-1", "model": "test-model", "session_id": "test-session"},
            fallback_fixture(), tmp,
        )
        assert not report["operations"]["oracle_ready"]
        assert report["operations"]["outcome"] == "ready"
        assert report["operations"]["content_verified"]
        assert report["snapshot_only"]["outcome"] == "ready"
        assert report["snapshot_only"]["content_verified"]
        assert not report["operations_changes_outcome"]
    finally:
        authority.stop()


def main():
    selection_test()
    insertion_conflict_test()
    with tempfile.TemporaryDirectory(prefix="agentvfs-g43-eval-") as directory:
        authority_test(Path(directory))
    with tempfile.TemporaryDirectory(prefix="agentvfs-g43-fallback-") as directory:
        authority_fallback_test(Path(directory))
    print("test_operation_merge_eval: all assertions passed")


if __name__ == "__main__":
    main()
