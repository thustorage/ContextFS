#!/usr/bin/env python3
"""Compare folded and direct-only operation chains on real independent edits."""
from __future__ import annotations

import argparse
import difflib
import hashlib
import json
import os
import shutil
import sys
import time
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[1]
sys.path.insert(0, str(HERE))

from collaboration_replay import (  # noqa: E402
    Authority,
    annotate_trajectory,
    apply_real_effect,
    attach_seeded_workspace,
    ensure_image,
    host_effect_path,
    load_jsonl,
    pi_edit_operations,
    seed_testbed,
    verify_seeded_commit,
)


class NoAlternativeError(ValueError):
    pass


@dataclass
class Alternative:
    path: str
    base: bytes
    pivot: bytes
    left: bytes
    right: bytes
    pivot_chain: list
    left_edit: dict
    right_edit: dict
    left_ops: list
    right_ops: list


def apply_pi_edits(data, step):
    text = data.decode("utf-8", "surrogateescape")
    for edit in step["edits"]:
        count = text.count(edit["oldText"])
        if count != 1:
            raise ValueError(f"oldText occurs {count} times")
        text = text.replace(edit["oldText"], edit["newText"], 1)
    return text.encode("utf-8", "surrogateescape")


def transition_ops(before, after, step):
    operations, capture = pi_edit_operations(before, after, step)
    if capture["status"] != "captured":
        raise ValueError(capture["reason"])
    return operations


def alternatives(base, edits):
    states = [base]
    for step in edits:
        states.append(apply_pi_edits(states[-1], step))
    for pivot_index in range(len(edits) - 1):
        pivot = states[pivot_index + 1]
        for left_index in range(pivot_index + 1, len(edits)):
            for right_index in range(pivot_index + 1, len(edits)):
                if left_index == right_index:
                    continue
                left_edit = edits[left_index]
                right_edit = edits[right_index]
                try:
                    left = apply_pi_edits(pivot, left_edit)
                    right = apply_pi_edits(pivot, right_edit)
                    if left == right:
                        continue
                    pivot_chain = [
                        (edits[index], transition_ops(states[index], states[index + 1], edits[index]))
                        for index in range(pivot_index + 1)
                    ]
                    left_ops = transition_ops(pivot, left, left_edit)
                    right_ops = transition_ops(pivot, right, right_edit)
                except ValueError:
                    continue
                yield Alternative(
                    edits[0]["path"], base, pivot, left, right,
                    pivot_chain, left_edit, right_edit, left_ops, right_ops,
                )


def find_alternative(base, edits):
    try:
        return next(alternatives(base, edits))
    except StopIteration as error:
        raise NoAlternativeError("no distinct independently replayable real edit pair") from error


def byte_changes(base, side, side_id):
    matcher = difflib.SequenceMatcher(a=list(base), b=list(side), autojunk=False)
    changes = []
    for tag, start, end, new_start, new_end in matcher.get_opcodes():
        if tag != "equal":
            changes.append((start, end, side[new_start:new_end], side_id))
    return changes


def changes_conflict(a, b):
    if a[3] == b[3]:
        return False
    a_start, a_end = a[0], a[1]
    b_start, b_end = b[0], b[1]
    if a_start == a_end and b_start == b_end:
        return a_start == b_start
    if a_start == a_end:
        return b_start <= a_start < b_end
    if b_start == b_end:
        return a_start <= b_start < a_end
    return a_start < b_end and b_start < a_end


def apply_byte_changes(base, changes):
    output = bytearray()
    cursor = 0
    for start, end, replacement, _ in sorted(changes, key=lambda item: (item[0], item[1], item[3])):
        if start < cursor or end > len(base):
            return None
        output.extend(base[cursor:start])
        output.extend(replacement)
        cursor = end
    output.extend(base[cursor:])
    return bytes(output)


def merge_byte_changes(base, changes):
    unique = []
    for change in sorted(changes, key=lambda item: (item[0], item[1], item[3])):
        if unique and unique[-1][:3] == change[:3]:
            continue
        if unique and changes_conflict(unique[-1], change):
            return None
        unique.append(change)
    return apply_byte_changes(base, unique)


def change_analysis(base, left, right):
    changes = {
        "left": byte_changes(base, left, 0),
        "right": byte_changes(base, right, 1),
    }
    result = {
        side: [
            {"start": start, "end": end, "replacement_bytes": len(replacement)}
            for start, end, replacement, _ in side_changes
        ]
        for side, side_changes in changes.items()
    }
    result["conflicting_ranges"] = [
        {
            "left": {"start": left_change[0], "end": left_change[1]},
            "right": {"start": right_change[0], "end": right_change[1]},
        }
        for left_change in changes["left"]
        for right_change in changes["right"]
        if left_change[:3] != right_change[:3]
        and changes_conflict(left_change, right_change)
    ]
    return result


def load_alternative(instance, frozen, generation, seed_root, path):
    annotated, info = annotate_trajectory(instance, frozen, generation, seed_root / "annotation")
    ensure_image(info["image"], info["image_digests"])
    try:
        seed_testbed(info["image"], seed_root / "seed")
        verify_seeded_commit(seed_root / "seed", info["base_commit"])
        edits = [
            step for step in annotated
            if step["kind"] == "edit" and step.get("source") != "trace" and step["path"] == path
        ]
        if not edits:
            raise NoAlternativeError(f"no Pi edits for {path}")
        base = (seed_root / "seed" / path.removeprefix("/testbed/")).read_bytes()
    finally:
        shutil.rmtree(seed_root / "seed", ignore_errors=True)
    alternative = find_alternative(base, edits)
    return info, alternative


def normalize_tree_mtime(root):
    for directory, dirnames, filenames in os.walk(root, topdown=False):
        dirnames[:] = [name for name in dirnames if name != ".agentvfs"]
        paths = [Path(directory)] + [Path(directory) / name for name in filenames + dirnames]
        for path in paths:
            if ".agentvfs" not in path.parts:
                os.utime(path, ns=(1700000000000000000, 1700000000000000000), follow_symlinks=False)


def write_commit(client, workspace, branch, base, root, content, step, operations, info, create=False):
    if create:
        client.workspace_create(workspace, branch, from_head=base, root=str(root))
    host_effect_path(root, step)[1].write_bytes(content)
    normalize_tree_mtime(root)
    result = client.commit(
        workspace,
        agent=f"pi:{info['model']}",
        task=info["instance"],
        turn=step["turn"],
        tool_call=step["tool_call"],
        edit_ops=operations,
    )
    return result["commit"]


def publish_chain(client, info, alternative, role, base, run_dir):
    workspace = f"{role}-chain"
    root = run_dir / workspace
    head = base
    state = alternative.base
    for step, operations in alternative.pivot_chain:
        state = apply_pi_edits(state, step)
        head = write_commit(
            client, workspace, f"agents/{role}/chain", head, root,
            state, step, operations, info, create=(head == base),
        )
    state = alternative.left if role == "left" else alternative.right
    step = alternative.left_edit if role == "left" else alternative.right_edit
    operations = alternative.left_ops if role == "left" else alternative.right_ops
    head = write_commit(
        client, workspace, f"agents/{role}/chain", None, root,
        state, step, operations, info,
    )
    return workspace, head


def publish_direct(client, info, alternative, role, base, run_dir):
    state = alternative.left if role == "left" else alternative.right
    step = alternative.left_edit if role == "left" else alternative.right_edit
    operations = alternative.left_ops if role == "left" else alternative.right_ops
    workspace = f"{role}-direct"
    root = run_dir / workspace
    head = write_commit(
        client, workspace, f"agents/{role}/direct", base, root,
        state, step, operations, info, create=True,
    )
    return workspace, head


def merge_plan_outcome(client, workspace, source):
    plan = client.merge_plan(workspace, source)
    return plan, "ready" if plan["status"] == "ready" else "conflicted"


def run_evaluation(authority, client, info, alternative, run_dir):
    seed = run_dir / "base"
    seed.mkdir()
    relative, target = host_effect_path(seed, {"path": alternative.path})
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(alternative.base)
    normalize_tree_mtime(seed)
    attach_seeded_workspace(client, "base", "base", seed)
    base = client.commit(
        "base", agent="gate42-bootstrap", task=info["instance"], turn=0, tool_call="base"
    )["commit"]
    left_ws, left_head = publish_chain(client, info, alternative, "left", base, run_dir)
    right_ws, right_head = publish_chain(client, info, alternative, "right", base, run_dir)
    left_direct_ws, left_direct_head = publish_direct(client, info, alternative, "left", base, run_dir)
    right_direct_ws, right_direct_head = publish_direct(client, info, alternative, "right", base, run_dir)
    for folded, direct in ((left_head, left_direct_head), (right_head, right_direct_head)):
        if client.show(folded)["commit"]["commit"]["tree"] != client.show(direct)["commit"]["commit"]["tree"]:
            raise AssertionError("folded/direct final trees differ, invalid baseline")
    folded_plan, folded_outcome = merge_plan_outcome(client, left_ws, "agents/right/chain")
    direct_plan, direct_outcome = merge_plan_outcome(client, left_direct_ws, "agents/right/direct")
    folded_expected = merge_byte_changes(
        alternative.base,
        byte_changes(alternative.base, alternative.left, 0)
        + byte_changes(alternative.base, alternative.right, 1),
    )
    direct_expected = folded_expected
    client.checkpoint()
    authority.kill9()
    client = authority.start()
    client.workspace_attach(left_ws, branch="agents/left/chain")
    client.workspace_attach(right_ws, branch="agents/right/chain")
    client.workspace_attach(left_direct_ws, branch="agents/left/direct")
    client.workspace_attach(right_direct_ws, branch="agents/right/direct")
    if client.merge_status(folded_plan["id"])["status"] != folded_plan["status"]:
        raise AssertionError("folded plan changed across authority restart")
    if client.merge_status(direct_plan["id"])["status"] != direct_plan["status"]:
        raise AssertionError("direct plan changed across authority restart")
    if folded_outcome == "ready":
        folded_merge = client.merge_commit(folded_plan["id"])["commit"]
    else:
        folded_merge = None
    if direct_outcome == "ready":
        direct_merge = client.merge_commit(direct_plan["id"])["commit"]
    else:
        for conflict in direct_plan["conflicts"]:
            client.merge_resolve(direct_plan["id"], path_hex=conflict["path_hex"], resolution="theirs")
        direct_merge = client.merge_commit(direct_plan["id"])["commit"]
    client.checkpoint()
    client.gc()
    authority.kill9()
    client = authority.start()
    report = {
        "supported": True,
        "instance": info["instance"],
        "model": info["model"],
        "session_id": info["session_id"],
        "path": alternative.path,
        "pivot": {
            "turn": alternative.pivot_chain[-1][0]["turn"],
            "tool_call": alternative.pivot_chain[-1][0]["tool_call"],
        },
        "left": {
            "turn": alternative.left_edit["turn"],
            "tool_call": alternative.left_edit["tool_call"],
        },
        "right": {
            "turn": alternative.right_edit["turn"],
            "tool_call": alternative.right_edit["tool_call"],
        },
        "folded": {
            "outcome": folded_outcome,
            "merge": folded_merge,
            "resolver_interventions": 0,
            "conflicts": [
                {"path": conflict["path"], "kind": conflict["kind"]}
                for conflict in folded_plan["conflicts"]
            ],
        },
        "direct_commit_only": {
            "outcome": direct_outcome,
            "merge": direct_merge,
            "resolver_interventions": 0 if direct_outcome == "ready" else 1,
            "conflicts": [
                {"path": conflict["path"], "kind": conflict["kind"]}
                for conflict in direct_plan["conflicts"]
            ],
        },
        "folding_changes_outcome": folded_outcome == "ready" and direct_outcome != "ready",
        "independent_oracle_ready": folded_expected is not None,
        "independent_byte_ranges": change_analysis(
            alternative.base, alternative.left, alternative.right
        ),
        "topology": "independent real alternative edits from one pivot; flattened direct-only heads share final trees but not history",
        "natural_multi_agent_trace": False,
        "live_llm_calls": 0,
    }
    if folded_merge is not None:
        if folded_expected is None:
            raise AssertionError("folded merge was ready but the independent operation oracle conflicted")
        verify_root = run_dir / "verify-folded"
        client.workspace_create("verify-folded", "verify/folded", from_head=folded_merge, root=str(verify_root))
        _, target = host_effect_path(verify_root, {"path": alternative.path})
        actual = target.read_bytes()
        if actual != folded_expected:
            raise AssertionError("folded merge content differs from independent operation oracle")
        details = client.show(folded_merge)["commit"]["commit"]
        if details["parents"] != [left_head, right_head]:
            raise AssertionError(f"folded merge parents mismatch: {details['parents']}")
        report["folded"]["content_verified"] = True
        report["folded"]["ancestry_verified"] = True
    if direct_outcome == "ready":
        if direct_expected is None:
            raise AssertionError("direct merge was ready but the independent operation oracle conflicted")
        verify_root = run_dir / "verify-direct"
        client.workspace_create("verify-direct", "verify/direct", from_head=direct_merge, root=str(verify_root))
        _, target = host_effect_path(verify_root, {"path": alternative.path})
        if target.read_bytes() != direct_expected:
            raise AssertionError("direct merge content differs from independent operation oracle")
        details = client.show(direct_merge)["commit"]["commit"]
        if details["parents"] != [left_direct_head, right_direct_head]:
            raise AssertionError(f"direct merge parents mismatch: {details['parents']}")
        report["direct_commit_only"]["content_verified"] = True
        report["direct_commit_only"]["ancestry_verified"] = True
    if direct_merge is not None:
        report["direct_commit_only"]["final_content"] = "right alternative selected by resolver" if direct_outcome != "ready" else "automatic merge"
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--instance", default="scikit-learn__scikit-learn-11310")
    parser.add_argument("--frozen", default=str(HERE / "frozen500"))
    parser.add_argument("--generation", default=str(HERE / "out/qwen500-full-io"))
    parser.add_argument("--out-dir", default=str(REPO / "out/gate42-operation-merge-evaluation"))
    parser.add_argument("--repo-bin", default=os.environ.get("AGENTVFS_REPO_BIN", str(REPO / "target/debug/agentvfs-repo")))
    parser.add_argument("--path", default="/testbed/sklearn/model_selection/_search.py")
    args = parser.parse_args()
    out_parent = Path(args.out_dir).resolve()
    out_parent.mkdir(parents=True, exist_ok=True)
    run_dir = out_parent / f"{args.instance}-{int(time.time())}-{os.getpid()}"
    run_dir.mkdir()
    try:
        info, alternative = load_alternative(args.instance, args.frozen, args.generation, run_dir, args.path)
    except NoAlternativeError as error:
        report = {
            "supported": False,
            "instance": args.instance,
            "path": args.path,
            "reason": str(error),
            "natural_multi_agent_trace": False,
            "live_llm_calls": 0,
        }
        (run_dir / "evaluation.json").write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")
        (out_parent / "latest-evaluation.json").write_text(json.dumps({"report": str(run_dir / "evaluation.json")}, indent=2) + "\n")
        print(json.dumps({"gate42": "UNSUPPORTED", "report": report}, indent=2, sort_keys=True))
        return
    authority = Authority(run_dir / "authority", args.repo_bin)
    try:
        client = authority.start()
        report = run_evaluation(authority, client, info, alternative, run_dir)
        (run_dir / "evaluation.json").write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")
        (out_parent / "latest-evaluation.json").write_text(json.dumps({"report": str(run_dir / "evaluation.json")}, indent=2) + "\n")
        print(json.dumps({"gate42": "PASS", "report": report}, indent=2, sort_keys=True))
    finally:
        authority.stop()


if __name__ == "__main__":
    main()
