#!/usr/bin/env python3
"""Compare operation-bearing and snapshot merges from one shared pivot."""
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


def operation_changes(operations, path, side):
    expected_path = path.removeprefix("/testbed").encode()
    changes = []
    for operation in operations:
        if bytes.fromhex(operation["path_hex"]) != expected_path:
            raise ValueError("operation path differs from the evaluated file")
        changes.append((
            operation["start"], operation["end"],
            bytes.fromhex(operation["replacement_hex"]), side,
        ))
    return changes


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


def publish_pivot(client, info, alternative, base, run_dir):
    root = run_dir / "shared-pivot"
    head = base
    state = alternative.base
    for step, operations in alternative.pivot_chain:
        state = apply_pi_edits(state, step)
        head = write_commit(
            client, "shared-pivot", "agents/shared/pivot", head, root,
            state, step, operations, info, create=(head == base),
        )
    if state != alternative.pivot:
        raise AssertionError("shared pivot content differs from the recorded pivot")
    return head


def publish_alternative(client, info, alternative, role, pivot, with_operations, run_dir):
    arm = "operations" if with_operations else "snapshot"
    state = alternative.left if role == "left" else alternative.right
    step = alternative.left_edit if role == "left" else alternative.right_edit
    operations = alternative.left_ops if role == "left" else alternative.right_ops
    workspace = f"{role}-{arm}"
    root = run_dir / workspace
    head = write_commit(
        client, workspace, f"agents/{role}/{arm}", pivot, root,
        state, step, operations if with_operations else [], info, create=True,
    )
    return workspace, head


def merge_plan_outcome(client, workspace, source):
    plan = client.merge_plan(workspace, source)
    return plan, "ready" if plan["status"] == "ready" else "conflicted"


def complete_merge(client, plan):
    for conflict in plan["conflicts"]:
        client.merge_resolve(plan["id"], path_hex=conflict["path_hex"], resolution="theirs")
    return client.merge_commit(plan["id"])["commit"]


def verify_merge(client, run_dir, alternative, arm, report, merge, outcome, expected, parents):
    details = client.show(merge)["commit"]["commit"]
    if details["parents"] != parents:
        raise AssertionError(f"{arm} merge parents mismatch: {details['parents']}")
    verify_root = run_dir / f"verify-{arm}"
    client.workspace_create(f"verify-{arm}", f"verify/{arm}", from_head=merge, root=str(verify_root))
    _, target = host_effect_path(verify_root, {"path": alternative.path})
    actual = target.read_bytes()
    if outcome == "ready":
        if expected is None:
            raise AssertionError(f"{arm} merge was ready but its independent oracle conflicted")
        if actual != expected:
            raise AssertionError(f"{arm} merge content differs from its independent oracle")
        report["final_content"] = "automatic merge"
    else:
        if actual != alternative.right:
            raise AssertionError(f"{arm} resolution did not select the right alternative")
        report["final_content"] = "right alternative selected by resolver"
    report["content_verified"] = True
    report["ancestry_verified"] = True


def run_evaluation(authority, client, info, alternative, run_dir):
    seed = run_dir / "base"
    seed.mkdir()
    _, target = host_effect_path(seed, {"path": alternative.path})
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(alternative.base)
    normalize_tree_mtime(seed)
    attach_seeded_workspace(client, "base", "base", seed)
    base = client.commit(
        "base", agent="gate43-bootstrap", task=info["instance"], turn=0, tool_call="base"
    )["commit"]
    pivot = publish_pivot(client, info, alternative, base, run_dir)

    published = {}
    attachments = []
    for arm, with_operations in (("operations", True), ("snapshot_only", False)):
        left_ws, left_head = publish_alternative(
            client, info, alternative, "left", pivot, with_operations, run_dir
        )
        right_ws, right_head = publish_alternative(
            client, info, alternative, "right", pivot, with_operations, run_dir
        )
        plan, outcome = merge_plan_outcome(client, left_ws, f"agents/right/{'operations' if with_operations else 'snapshot'}")
        if plan["base"] != pivot:
            raise AssertionError(f"{arm} merge base {plan['base']} is not shared pivot {pivot}")
        if plan["ours"] != left_head or plan["theirs"] != right_head:
            raise AssertionError(f"{arm} plan does not merge the two published final heads")
        published[arm] = {
            "plan": plan, "outcome": outcome, "left_head": left_head, "right_head": right_head,
        }
        attachments.extend(((left_ws, f"agents/left/{'operations' if with_operations else 'snapshot'}"),
                            (right_ws, f"agents/right/{'operations' if with_operations else 'snapshot'}")))

    for role in ("left", "right"):
        operation_tree = client.show(published["operations"][f"{role}_head"])["commit"]["commit"]["tree"]
        snapshot_tree = client.show(published["snapshot_only"][f"{role}_head"])["commit"]["commit"]["tree"]
        if operation_tree != snapshot_tree:
            raise AssertionError(f"{role} operation/snapshot final trees differ")

    expected = {
        "operations": merge_byte_changes(
            alternative.pivot,
            operation_changes(alternative.left_ops, alternative.path, 0)
            + operation_changes(alternative.right_ops, alternative.path, 1),
        ),
        "snapshot_only": merge_byte_changes(
            alternative.pivot,
            byte_changes(alternative.pivot, alternative.left, 0)
            + byte_changes(alternative.pivot, alternative.right, 1),
        ),
    }
    client.checkpoint()
    authority.kill9()
    client = authority.start()
    for workspace, branch in attachments:
        client.workspace_attach(workspace, branch=branch)
    for arm in published.values():
        if client.merge_status(arm["plan"]["id"])["status"] != arm["plan"]["status"]:
            raise AssertionError("merge plan changed across authority restart")

    merges = {arm: complete_merge(client, values["plan"]) for arm, values in published.items()}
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
            "commit": pivot,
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
        "shared_merge_base_verified": True,
        "same_final_trees_verified": True,
        "multi_commit_folding_evaluated": False,
        "operations_changes_outcome": (
            published["operations"]["outcome"] == "ready"
            and published["snapshot_only"]["outcome"] != "ready"
        ),
        "independent_byte_ranges": change_analysis(
            alternative.pivot, alternative.left, alternative.right
        ),
        "topology": "one shared pivot commit; operation and snapshot arms have identical merge bases and final trees",
        "natural_multi_agent_trace": False,
        "live_llm_calls": 0,
    }
    for arm, values in published.items():
        plan = values["plan"]
        report[arm] = {
            "outcome": values["outcome"],
            "merge": merges[arm],
            "resolver_interventions": len(plan["conflicts"]) if values["outcome"] != "ready" else 0,
            "oracle_ready": expected[arm] is not None,
            "conflicts": [
                {"path": conflict["path"], "kind": conflict["kind"]}
                for conflict in plan["conflicts"]
            ],
        }
        verify_merge(
            client, run_dir, alternative, arm, report[arm], merges[arm], values["outcome"],
            expected["snapshot_only"], [values["left_head"], values["right_head"]],
        )
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--instance", default="scikit-learn__scikit-learn-11310")
    parser.add_argument("--frozen", default=str(HERE / "frozen500"))
    parser.add_argument("--generation", default=str(HERE / "out/qwen500-full-io"))
    parser.add_argument("--out-dir", default=str(REPO / "out/gate43-shared-pivot-merge"))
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
        print(json.dumps({"gate43": "UNSUPPORTED", "report": report}, indent=2, sort_keys=True))
        return
    authority = Authority(run_dir / "authority", args.repo_bin)
    try:
        client = authority.start()
        report = run_evaluation(authority, client, info, alternative, run_dir)
        (run_dir / "evaluation.json").write_text(json.dumps(report, indent=2, sort_keys=True) + "\n")
        (out_parent / "latest-evaluation.json").write_text(json.dumps({"report": str(run_dir / "evaluation.json")}, indent=2) + "\n")
        print(json.dumps({"gate43": "PASS", "report": report}, indent=2, sort_keys=True))
    finally:
        authority.stop()


if __name__ == "__main__":
    main()
